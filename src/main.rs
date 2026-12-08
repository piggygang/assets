//! The tools behind assets.piggygang.net: upload a collection's files to the Blob store and read
//! them back through the domain (PIG-190), and point the collections' on-chain metadata URIs at
//! them (PIG-204). One binary, one subcommand per tool; .cargo/config.toml names each, so
//! `cargo upload …` runs `assets upload …`.

mod blob;
mod chain;
mod cmd;
mod metadata;
mod solana;
mod store;
mod util;

use clap::Parser;

#[derive(Parser)]
#[command(
    name = "assets",
    version,
    about = "Uploads and verifies the files behind assets.piggygang.net, and points on-chain metadata URIs at them"
)]
enum Cli {
    /// Uploads a collection's files to the Blob store (PIG-190).
    Upload(cmd::upload::Args),
    /// Reads a collection's files back through the domain and checks them against the manifests.
    Verify(cmd::verify::Args),
    /// Plans or checks a collection's on-chain URIs against its manifest; reads only (PIG-204).
    Uris(cmd::uris::Args),
    /// Sends the URI updates a plan lists; signs.
    SendUris(cmd::send_uris::Args),
    /// Starts a local validator with copies of mainnet NFTs, for the rehearsal.
    Localnet(cmd::localnet::Args),
    /// Mints the rehearsal's fixtures on devnet or localnet.
    Fixtures(cmd::fixtures::Args),
    /// Rehearses the metadata update on the fixtures.
    Rehearse(cmd::rehearse::Args),
}

fn main() {
    let cli = Cli::parse();
    // Every tool but verify, which needs no secret, reads .env.local: before the runtime starts,
    // while this is the only thread.
    if !matches!(cli, Cli::Verify(_)) {
        util::load_env_file(&util::repo().join(".env.local"));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let result = runtime.block_on(async move {
        match cli {
            Cli::Upload(args) => cmd::upload::run(args).await,
            Cli::Verify(args) => cmd::verify::run(args).await,
            Cli::Uris(args) => cmd::uris::run(args).await,
            Cli::SendUris(args) => cmd::send_uris::run(args).await,
            Cli::Localnet(args) => cmd::localnet::run(args).await,
            Cli::Fixtures(args) => cmd::fixtures::run(args).await,
            Cli::Rehearse(args) => cmd::rehearse::run(args).await,
        }
    });
    let code = result.unwrap_or_else(|err| {
        eprintln!("{err:#}");
        1
    });
    std::process::exit(code);
}
