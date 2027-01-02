use cadre_runtime::session;
use std::io;

#[tokio::main(flavor = "current_thread")]
async fn serve() -> io::Result<()> {
    session::serve().await
}

fn main() -> io::Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("serve") => serve(),
        Some("schema") => {
            println!("{}", serde_json::to_string_pretty(&session::schema())?);
            Ok(())
        }
        Some("--version") => {
            println!("cadre-runtime {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => Err(io::Error::other(
            "usage: cadre-runtime serve|schema|--version",
        )),
    }
}
