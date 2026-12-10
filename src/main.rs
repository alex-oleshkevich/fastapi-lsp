mod check;
mod cli;
mod config;
mod features;
mod fixes;
mod linking;
mod offset;
mod parsing;
mod routes;
mod server;
mod state;
mod uri;
mod util;
mod watcher;

use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use cli::{CheckArgs, LspArgs, RoutesArgs};

const BUILD_TIMESTAMP: &str = env!("BUILD_TIMESTAMP");

#[derive(Parser)]
#[command(name = "fastapi-lsp", version = BUILD_TIMESTAMP)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Run in stdio mode — alias for `lsp` with stdio transport (for editors that omit the subcommand)
    #[arg(long, hide = true)]
    stdio: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Start the language server
    Lsp(LspArgs),
    /// Run diagnostics once and exit (CI / pre-commit)
    Check(CheckArgs),
    /// Print the resolved route table and exit
    Routes(RoutesArgs),
}

/// Stack of every runtime thread and of the thread driving `async_main`: AST walkers recurse
/// per nesting level, and a generated file with thousands of chained terms must not overflow
/// the default 2 MiB (H1). Only touched pages count towards RSS.
const THREAD_STACK: usize = 64 << 20;

/// Blocking-pool cap. stdin and stdout have their own threads (`server::stdio_pipes`) and
/// CPU-heavy jobs are bounded separately (`server::spawn_heavy`), so the pool only needs room
/// for those jobs plus cheap file and config reads.
const MAX_BLOCKING_THREADS: usize = 16;

/// One malloc arena for the whole process. glibc otherwise gives each contending thread its
/// own arena (up to 8 per core) and keeps memory freed there for that arena only; relinks
/// run on whichever pool thread is free, so every arena ends up holding a snapshot-sized
/// hole and RSS climbed to gigabytes over a long editor session. Must run before any thread
/// is spawned.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn limit_malloc_arenas() {
    // SAFETY: only tunes an allocator parameter; no other thread exists yet.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
    }
}

fn main() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    limit_malloc_arenas();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(MAX_BLOCKING_THREADS)
        .thread_stack_size(THREAD_STACK)
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error: failed to start async runtime: {err}");
            std::process::exit(1);
        }
    };
    // `block_on` runs `async_main` (and the CLI's parsing) on the calling thread: give it the
    // same stack as the runtime threads.
    let main = std::thread::Builder::new()
        .name("main".to_owned())
        .stack_size(THREAD_STACK)
        .spawn(move || runtime.block_on(async_main()));
    match main.map(|handle| handle.join()) {
        Ok(Ok(())) => {}
        // The panic hook already reported it.
        Ok(Err(_)) => std::process::exit(101),
        Err(err) => {
            eprintln!("error: failed to start main thread: {err}");
            std::process::exit(1);
        }
    }
}

async fn async_main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    tracing::info!(
        "{} v{} (built {}) starting",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        BUILD_TIMESTAMP,
    );

    let cli = Cli::parse();

    // Bare `--stdio` without a subcommand is an editor-compat alias for the lsp subcommand.
    let command = cli.command.unwrap_or(Command::Lsp(LspArgs {
        tcp: false,
        address: "127.0.0.1".parse().unwrap(),
        port: 9257,
    }));

    match command {
        Command::Lsp(args) => {
            let tcp = args.tcp.then_some((args.address, args.port));
            server::run(tcp).await;
        }
        Command::Check(args) => {
            if !args.only.is_empty() && !args.ignore.is_empty() {
                eprintln!("error: --only and --ignore are mutually exclusive");
                std::process::exit(2);
            }
            let exit_code = check::run(args).await;
            std::process::exit(exit_code);
        }
        Command::Routes(args) => {
            let exit_code = routes::run(args).await;
            std::process::exit(exit_code);
        }
    }
}
