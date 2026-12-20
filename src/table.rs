//! Reads the definition of a table from the database.

use anyhow::{Result, bail};
use postgres::Transaction;

use crate::names::{quote, same};

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    /// The full type, such as `character varying(20)`.
    pub ty: String,
    /// The name of the type without modifiers, such as `varchar`. For a domain, of its base type.
    pub base: String,
    /// The maximum number of characters, for varchar(n) and char(n).
    pub max_length: Option<i32>,
    /// Computed from other columns, so it can never be written.
    pub computed: bool,
    /// Numbered by the database: an identity column, or one that takes its default from a sequence.
    pub numbered: bool,
    /// An identity column that refuses values unless told otherwise.
    pub always_numbered: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Geometry {
    pub column: String,
    pub geography: bool,
    /// Upper-case without suffix, such as MULTILINESTRING. GEOMETRY means any type.
    pub ty: String,
    /// 0 if unknown.
    pub srid: i32,
    /// Whether the column wants heights and measures. None if it takes anything.
    pub dims: Option<(bool, bool)>,
    pub indexed: bool,
}

#[derive(Debug, Clone)]
pub struct Table {
    pub schema: String,
    pub name: String,
    pub columns: Vec<Column>,
    pub geometries: Vec<Geometry>,
    /// The columns of the primary key and of unique constraints and indexes, primary key first.
    pub unique: Vec<Vec<String>>,
}

impl Table {
    pub fn sql(&self) -> String {
        format!("{}.{}", quote(&self.schema), quote(&self.name))
    }

    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns
            .iter()
            .find(|c| c.name == name)
            .or_else(|| self.columns.iter().find(|c| same(&c.name, name)))
    }

    /// Returns None if the table does not exist.
    pub fn read(tx: &mut Transaction, schema: &str, name: &str) -> Result<Option<Table>> {
        let row = tx.query_opt(
            "SELECT c.oid, c.relkind::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = $1 AND c.relname = $2",
            &[&schema, &name],
        )?;
        let Some(row) = row else { return Ok(None) };
        let oid: u32 = row.get(0);
        let kind: String = row.get(1);
        match kind.as_str() {
            "r" | "p" => {}
            "v" | "m" => bail!("{schema}.{name} is a view, and Jumbo can only load into tables"),
            "f" => bail!("{schema}.{name} is a foreign table, which Jumbo cannot load into"),
            _ => bail!("{schema}.{name} exists, but is not a table"),
        }

        let columns = tx
            .query(
                "SELECT a.attname, format_type(a.atttypid, a.atttypmod), b.typname,
                        a.atttypmod, a.attidentity::text, a.attgenerated::text,
                        coalesce(pg_get_expr(d.adbin, d.adrelid), '') LIKE 'nextval(%', t.typtypmod
                 FROM pg_attribute a
                 JOIN pg_type t ON t.oid = a.atttypid
                 JOIN pg_type b ON b.oid = CASE t.typtype WHEN 'd' THEN t.typbasetype ELSE t.oid END
                 LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
                 WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped
                 ORDER BY a.attnum",
                &[&oid],
            )?
            .iter()
            .map(|r| {
                let base: String = r.get(2);
                let typmod = r.get::<_, i32>(3).max(r.get(7));
                let identity: String = r.get(4);
                Column {
                    name: r.get(0),
                    ty: r.get(1),
                    max_length: (matches!(base.as_str(), "varchar" | "bpchar") && typmod > 4)
                        .then_some(typmod - 4),
                    base,
                    computed: !r.get::<_, String>(5).is_empty(),
                    numbered: !identity.is_empty() || r.get(6),
                    always_numbered: identity == "a",
                }
            })
            .collect();

        // The views also know columns that are limited by constraints instead of by their type.
        let geometries = tx
            .query(
                "SELECT g.name, g.geography, upper(g.type), g.srid, a.atttypmod = -1, g.dims,
                        EXISTS (SELECT 1 FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid
                                JOIN pg_am am ON am.oid = ic.relam
                                WHERE i.indrelid = a.attrelid AND i.indkey[0] = a.attnum
                                  AND am.amname IN ('gist', 'spgist', 'brin'))
                 FROM (SELECT f_geometry_column::text AS name, false AS geography, type::text, srid,
                              coord_dimension AS dims
                       FROM geometry_columns WHERE f_table_schema = $1 AND f_table_name = $2
                       UNION ALL
                       SELECT f_geography_column::text, true, type::text, srid, coord_dimension
                       FROM geography_columns WHERE f_table_schema = $1 AND f_table_name = $2) g
                 JOIN pg_attribute a ON a.attrelid = $3 AND a.attname = g.name
                 ORDER BY a.attnum",
                &[&schema, &name, &oid],
            )?
            .iter()
            .map(|r| {
                let full: String = r.get(2);
                let free: bool = r.get(4);
                let dims: i32 = r.get(5);
                // The type is POINTM for measures without heights, and POINT in all other cases.
                let measured = dims == 3 && full.ends_with('M');
                let ty = full.trim_end_matches("ZM").trim_end_matches(['Z', 'M']).to_string();
                Geometry {
                    column: r.get(0),
                    geography: r.get(1),
                    ty,
                    srid: r.get(3),
                    dims: (!free).then_some((dims >= 3 && !measured, dims == 4 || measured)),
                    indexed: r.get(6),
                }
            })
            .collect();

        let unique = tx
            .query(
                "SELECT array_agg(a.attname::text ORDER BY k.n)
                 FROM pg_index i
                 CROSS JOIN LATERAL unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, n)
                 JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
                 WHERE i.indrelid = $1 AND i.indisunique AND i.indisvalid
                   AND i.indpred IS NULL AND i.indexprs IS NULL AND k.n <= i.indnkeyatts
                 GROUP BY i.indexrelid, i.indisprimary
                 ORDER BY i.indisprimary DESC, i.indexrelid",
                &[&oid],
            )?
            .iter()
            .map(|r| r.get(0))
            .collect();

        Ok(Some(Table { schema: schema.into(), name: name.into(), columns, geometries, unique }))
    }
}
