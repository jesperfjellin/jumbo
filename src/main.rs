mod cli;
mod connect;
mod encoding;
mod inspect;
mod load;
mod names;
mod plan;
mod progress;
mod reader;
mod report;
mod source;
mod sync;
mod table;

use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::Parser;
use serde_json::json;

use crate::cli::{Cli, Command, LoadArgs};
use crate::connect::{Connector, explain};

// Only linked, to get the GDAL that is built with the program.
extern crate gdal_src;

fn main() -> ExitCode {
    let cli = Cli::parse();
    source::init();
    let result = match cli.command {
        Command::Load(args) => run_load(*args),
        Command::Inspect(args) => inspect::run(&args).map(|()| true),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("error: {}", explain(&error));
            ExitCode::FAILURE
        }
    }
}

/// Returns whether everything was loaded.
fn run_load(mut args: LoadArgs) -> Result<bool> {
    load::split_table(&mut args.options);
    let options = &args.options;
    let (groups, notes) = load::plan(&args.paths, options)?;
    for note in &notes {
        eprintln!("note: {note}");
    }
    if groups.is_empty() {
        bail!("there is nothing to load");
    }

    let mut connector = Connector::new(&args.connection)?;
    let (mut reports, mut failures) = (Vec::new(), Vec::new());
    let all_good = load::run(&mut connector, &groups, options, args.dry_run, |group, outcome| {
        if !args.json {
            println!("{}", group.title(options));
        }
        match outcome {
            Ok(report) => {
                if !args.json {
                    println!("{}", report.text());
                }
                reports.push(report.clone());
            }
            Err(failure) => {
                if !args.json {
                    println!("  failed, nothing was changed\n");
                }
                eprintln!("error: {}: {}", failure.table, failure.error);
                failures.push(failure.clone());
            }
        }
    })?;
    if args.json {
        let result = json!({ "loaded": reports, "failed": failures });
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else if groups.len() > 1 {
        let done = if args.dry_run { "checked" } else { "loaded" };
        println!("{} of {} tables {done}", reports.len(), groups.len());
    }
    Ok(all_good)
}
