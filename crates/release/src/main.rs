//! Signs an update for the release workflow. The seed comes in on stdin, so it shows in no process list.

use std::io::Read;

use anyhow::{Context, bail};
use octopus_release::{KEY, Signer, verify};

const USAGE: &str = "octopus-release public-key < seed
octopus-release sign <version> <update> < seed
octopus-release verify <version> <update> <signature>";

fn signer() -> anyhow::Result<Signer> {
    let mut seed = String::new();
    std::io::stdin().read_to_string(&mut seed).context("read the seed")?;
    Signer::new(&seed)
}

fn read(update: &str) -> anyhow::Result<Vec<u8>> {
    std::fs::read(update).with_context(|| format!("read {update}"))
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["public-key"] => println!("{}", signer()?.public()),
        ["sign", version, update] => println!("{}", signer()?.sign(version, &read(update)?)?),
        ["verify", version, update, signature] => verify(KEY, version, &read(update)?, signature)?,
        _ => bail!(USAGE),
    }
    Ok(())
}
