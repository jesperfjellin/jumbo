//! The progress line. It is only shown in a terminal, and always on stderr.

use std::time::Duration;

use indicatif::{ProgressBar, ProgressStyle};

pub struct Progress(ProgressBar);

impl Progress {
    /// `label` says what is being loaded.
    pub fn new(label: &str) -> Progress {
        let bar = ProgressBar::new_spinner();
        bar.set_prefix(label.to_string());
        Progress(bar)
    }

    /// Starts counting features. `total` is None if the files do not tell.
    pub fn read(&self, total: Option<u64>) {
        let template = match total {
            Some(total) => {
                self.0.set_length(total);
                "{prefix}: reading {human_pos} of {human_len} [{bar:30}] {eta}"
            }
            None => "{prefix}: reading {human_pos} {spinner}",
        };
        self.start(template);
    }

    pub fn advance(&self, features: u64) {
        self.0.inc(features);
    }

    /// Shows a step that has no measure of progress.
    pub fn step(&self, message: &str) {
        self.0.set_message(message.to_string());
        self.start("{prefix}: {msg} {spinner} {elapsed}");
    }

    fn start(&self, template: &str) {
        let style = ProgressStyle::with_template(template).expect("the template is valid");
        self.0.set_style(style);
        self.0.enable_steady_tick(Duration::from_millis(120));
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.0.finish_and_clear();
    }
}
