//! Lagun process entry point.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![allow(unused_features)]

use std::io::IsTerminal;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(
    name = "lagun",
    version,
    about = "Lagun — web-based MySQL/MariaDB editor"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Start the Lagun web server.
    Serve(ServeArgs),
    /// Read or purge the private LDAP activity log.
    Audit(AuditArgs),
}

#[derive(Args)]
struct ServeArgs {
    /// Bind host.
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    /// Bind port.
    #[arg(long, default_value_t = 8080)]
    port: u16,
    /// Open the browser on startup.
    #[arg(long, default_value_t = true, num_args = 0..=1, default_missing_value = "true")]
    open: bool,
    /// Do not open the browser on startup.
    #[arg(long = "no-open", action = clap::ArgAction::SetTrue)]
    no_open: bool,
    /// Auto-reload on code changes (accepted for compatibility; restart manually).
    #[arg(long)]
    reload: bool,
    /// Path to the LDAPGate YAML config to enable authentication.
    #[arg(long)]
    ldap_config: Option<PathBuf>,
    /// LDAP username allowed to use the admin console. Repeatable.
    #[arg(long = "admin-user")]
    admin_users: Vec<String>,
    /// Server-managed connection profiles YAML.
    #[arg(long)]
    connections_config: Option<PathBuf>,
    /// Append application logs to this file.
    #[arg(long)]
    log_file: Option<PathBuf>,
}

#[derive(Args)]
struct AuditArgs {
    /// Only show events for this LDAP username.
    #[arg(long)]
    user: Option<String>,
    /// Only show events at or after this ISO date/time.
    #[arg(long)]
    since: Option<String>,
    /// Maximum rows to show.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=10000))]
    limit: u32,
    #[command(subcommand)]
    command: Option<AuditCommand>,
}

#[derive(Subcommand)]
enum AuditCommand {
    /// Delete audit events older than N days.
    Purge {
        #[arg(long, default_value_t = 90, value_parser = clap::value_parser!(u32).range(1..))]
        older_than: u32,
    },
}

fn main() {
    // Several dependency trees enable different rustls providers. Select one
    // explicitly so TLS probes and SSL database connections cannot panic.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let cli = Cli::parse();
    let command = cli.command.unwrap_or_else(|| {
        eprintln!("lagun: a command is required (try `lagun serve`)");
        std::process::exit(2);
    });
    let result = match command {
        Command::Serve(args) => run_serve(args),
        Command::Audit(args) => run_audit(args),
    };
    if let Err(error) = result {
        eprintln!("lagun: {error:#}");
        std::process::exit(1);
    }
}

fn init_logging(log_file: Option<&PathBuf>) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let stdout_layer = tracing_subscriber::fmt::layer()
        .with_target(true)
        .with_ansi(std::io::stdout().is_terminal());
    if let Some(path) = log_file {
        let _ = path.parent().map(std::fs::create_dir_all);
        let directory = path.parent().unwrap_or_else(|| std::path::Path::new("."));
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("lagun.log");
        let appender = tracing_appender::rolling::never(directory, name);
        let (writer, guard) = tracing_appender::non_blocking(appender);
        tracing_subscriber::registry()
            .with(filter)
            .with(stdout_layer)
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(writer)
                    .with_ansi(false)
                    .with_target(true),
            )
            .init();
        Some(guard)
    } else {
        tracing_subscriber::registry()
            .with(filter)
            .with(stdout_layer)
            .init();
        None
    }
}

fn run_serve(args: ServeArgs) -> anyhow::Result<()> {
    let _log_guard = init_logging(args.log_file.as_ref());
    if args.reload {
        const UNSUPPORTED: &str =
            "--reload is not supported by the Rust server; restart it after code changes";
        tracing::warn!("{UNSUPPORTED}");
    }
    if let Some(path) = &args.ldap_config {
        if !path.is_file() {
            anyhow::bail!("--ldap-config {} does not exist", path.display());
        }
        unsafe { std::env::set_var("LAGUN_LDAP_CONFIG", path) };
        println!("LDAP authentication enabled ({})", path.display());
    }
    if !args.admin_users.is_empty() {
        unsafe {
            std::env::set_var("LAGUN_ADMIN_USERS", args.admin_users.join(","));
        }
        println!(
            "Admin console enabled for {} LDAP user(s)",
            args.admin_users.len()
        );
    }
    if let Some(path) = &args.connections_config {
        if !path.is_file() {
            anyhow::bail!("--connections-config {} does not exist", path.display());
        }
        unsafe { std::env::set_var("LAGUN_CONNECTIONS_CONFIG", path) };
    }
    if let Some(path) = &args.log_file {
        unsafe { std::env::set_var("LAGUN_LOG_FILE", path) };
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("lagun-worker")
        .build()
        .context("could not create the async runtime")?;
    let host = args.host.clone();
    let port = args.port;
    let open_browser = args.open && !args.no_open;
    runtime.block_on(async move {
        let config = Arc::new(lagun::config::Config::from_env()?);
        let state = lagun::state::AppState::new(config).await?;
        let router = lagun::api::router(state.clone());
        let address = resolve_address(&host, port).await?;
        let listener = bind_listener(address)?;
        let local = listener.local_addr()?;
        let url = format!("http://{host}:{}", local.port());
        println!("Starting Lagun at {url}");
        if open_browser {
            let url = url.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                launch_browser(url);
            });
        }
        let shutdown_state = state.clone();
        let serve = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown_signal());
        let _ = serve.await.inspect_err(record_serve_error);
        shutdown_state.shutdown().await;
        Ok::<(), anyhow::Error>(())
    })
}

#[cfg(feature = "test-faults")]
fn launch_browser(_url: String) {
    // Coverage builds must not open a browser.
}

#[cfg(not(feature = "test-faults"))]
fn launch_browser(url: String) {
    let _ = open::that(url);
}

async fn resolve_address(host: &str, port: u16) -> anyhow::Result<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    let addresses = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("could not resolve {host}:{port}"))?;
    first_address(addresses, host, port)
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn first_address(
    mut addresses: impl Iterator<Item = SocketAddr>,
    host: &str,
    port: u16,
) -> anyhow::Result<SocketAddr> {
    addresses
        .next()
        .ok_or_else(|| anyhow::anyhow!("could not resolve {host}:{port}"))
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn record_serve_error(error: &std::io::Error) {
    tracing::error!(%error, "server stopped");
}

fn bind_listener(address: SocketAddr) -> anyhow::Result<tokio::net::TcpListener> {
    let socket = if address.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    socket.set_nodelay(true)?;
    socket.bind(address)?;
    let listener = socket.listen(4096)?;
    Ok(listener)
}

#[cfg(unix)]
#[cfg_attr(coverage_nightly, coverage(off))]
async fn wait_for_terminate() {
    if let Ok(mut signal) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        signal.recv().await;
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = wait_for_terminate();
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    tracing::info!("shutting down");
}

fn run_audit(args: AuditArgs) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let config = lagun::config::Config::from_env()?;
        let crypto = lagun::crypto::Crypto::new(config.crypto.clone());
        let store = lagun::store::Store::open(
            &config.db_path,
            crypto,
            config.sqlite_busy,
            config.sqlite_pool_size,
        )
        .await?;
        match args.command {
            Some(AuditCommand::Purge { older_than }) => {
                let cutoff = (chrono::Utc::now() - chrono::Duration::days(older_than as i64))
                    .to_rfc3339_opts(chrono::SecondsFormat::Micros, false);
                let removed = store.purge_audit(&cutoff).await?;
                println!("Purged {removed} audit events");
            }
            None => {
                let events = store
                    .list_audit(
                        args.user.as_deref(),
                        args.since.as_deref(),
                        args.limit as i64,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await?;
                for event in events {
                    println!(
                        "{} {} {} {} status={} {}ms",
                        event.occurred_at,
                        event.username,
                        event.method,
                        event.path,
                        event.status_code,
                        event.duration_ms
                    );
                    if let Some(details) = event.details
                        && !details.is_empty()
                    {
                        println!("  {details}");
                    }
                }
            }
        }
        store.close().await;
        Ok::<(), anyhow::Error>(())
    })
}
