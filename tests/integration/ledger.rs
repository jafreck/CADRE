//! Test-only bridge to the same SQLite ledgers as the Python and Node scenarios.
use cadre::{Error, Result};
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Clone)]
pub struct Ledger(PathBuf);

impl Ledger {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn query(&self, sql: &str, params: Value) -> Result<Vec<Value>> {
        let mut child = Command::new("python3")
            .args([
                "-I",
                "-c",
                r#"
import json, sqlite3, sys
db = sqlite3.connect(sys.argv[1], isolation_level=None)
db.row_factory = sqlite3.Row
print(json.dumps([dict(row) for row in db.execute(sys.argv[2], json.load(sys.stdin))]))
"#,
            ])
            .arg(&self.0)
            .arg(sql)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        serde_json::to_writer(child.stdin.take().unwrap(), &params)?;
        let result = child.wait_with_output()?;
        if !result.status.success() {
            return Err(Error::Callback(format!(
                "Ledger query failed: {}",
                result.status
            )));
        }
        Ok(serde_json::from_slice(&result.stdout)?)
    }
}
