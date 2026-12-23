//! A standalone executable with one startup path and a local validation mode.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use solti::{
    Agent, Catalog, Context,
    cli::{Cli, read_json, shutdown_signal},
    podium::{Http, Session},
    secrets::Secret,
};

type Error = Box<dyn std::error::Error>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    url: String,
    token_file: PathBuf,
}

struct Prepared {
    catalog: Catalog,
    link: Http,
}

fn prepare(path: &Path) -> Result<Prepared, Error> {
    let cfg: Config = read_json(path)?;
    let token = Secret::read(cfg.token_file)?;
    let link = Http::new(&cfg.url, token.expose())?;
    let mut catalog = Catalog::new();
    catalog.command("count", 1, |_: Context, input: Vec<String>| async move {
        Ok::<_, ()>(input.len())
    })?;
    Ok(Prepared { catalog, link })
}

fn capabilities(prepared: Prepared) -> Result<(), Error> {
    for op in prepared.catalog.capabilities() {
        println!("{} v{}  {:?}", op.operation, op.version, op.kind);
    }
    Ok(())
}

async fn serve(prepared: Prepared) -> Result<(), Error> {
    let stop = shutdown_signal()?;
    let agent = Agent::builder(prepared.catalog).build().await?;
    Session::new(agent, prepared.link).serve_until(stop).await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    Cli::parse_with_version(env!("CARGO_PKG_VERSION"))
        .run_with(prepare, |_| Ok(()), capabilities, serve)
        .await
}
