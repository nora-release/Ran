use clap::{Parser, Subcommand};
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use ran_core::{
    CommandPlugin, ControlCommand, DEFAULT_CONFIG_NAME, PluginRegistry, RanConfig, RanSession,
    SessionOptions, TargetGraph, Tone, log_line, set_raw_mode,
};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;
use tokio::sync::mpsc;

mod tui;

pub use ran_core;
pub use ran_core::{
    BuildOutcome, ChangeHint, DevPlugin, HookContext, RanError, ReloadOutcome,
    ResolvedTargetContribution, Result, TargetConfig,
};

/// Entry point builder for embedding `ran` as a project-local Rust dev dependency
/// (the Rust equivalent of `vite` in `devDependencies`).
///
/// ```no_run
/// #[tokio::main]
/// async fn main() -> std::process::ExitCode {
///     ran_dev::App::new()
///         // Register project-local Rust plugins here with `.plugin(MyPlugin)`
///         .run_cli()
///         .await
/// }
/// ```
pub struct App {
    registry: PluginRegistry,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    /// Creates a new `ran` app with only the minimal universal `command` plugin registered.
    /// Ecosystem plugins (`ran-plugin-rust`, `ran-plugin-xcode`, `ran-plugin-swift`, or your
    /// own custom `DevPlugin` implementations) are opt-in via `.plugin(...)`.
    pub fn new() -> Self {
        let mut registry = PluginRegistry::new();
        registry.register(CommandPlugin);
        Self { registry }
    }

    /// Registers an additional Rust plugin (or overrides a built-in plugin by name).
    pub fn plugin<P: DevPlugin + 'static>(mut self, plugin: P) -> Self {
        self.registry.register(plugin);
        self
    }

    /// Parses CLI arguments and runs `ran`.
    pub async fn run_cli(self) -> ExitCode {
        let cli = Cli::parse();
        self.run_with_args(cli).await
    }

    async fn run_with_args(self, cli: Cli) -> ExitCode {
        let result = match cli.command {
            Some(Commands::Plugins) => cmd_plugins(&self.registry, cli.config.as_deref()),
            Some(Commands::Graph) => cmd_graph(cli.config.as_deref(), cli.only.as_deref()),
            Some(Commands::Init { force }) => cmd_init(force),
            None => run_dev(cli, self.registry).await,
        };

        match result {
            Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
            Err(err) => {
                log_line("ran", Tone::Red, format!("{err}"));
                ExitCode::FAILURE
            }
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "ran",
    version,
    about = "Plugin-driven live dev orchestrator for native polyglot apps"
)]
struct Cli {
    /// Path to ran.toml (defaults to discovering upward from current directory)
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    /// Comma-separated subset of targets to run (dependencies included automatically)
    #[arg(long, value_delimiter = ',')]
    only: Option<Vec<String>>,

    /// Run initial build waves once and exit without watching
    #[arg(long)]
    once: bool,

    /// Build and watch without launching supervised apps or daemons
    #[arg(long)]
    no_launch: bool,

    /// Do not forward supervised app stdout/stderr to the terminal
    #[arg(long)]
    quiet_app: bool,

    /// Stream raw build tool stdout/stderr instead of compact Vite-style output
    #[arg(short, long)]
    verbose: bool,

    /// Print logs inline instead of the full-screen viewer with one tab per target
    #[arg(long)]
    no_tui: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// List available built-in, registered, and configured external plugins
    Plugins,
    /// Print resolved build waves and target dependencies from ran.toml
    Graph,
    /// Create a starter ran.toml in the current directory
    Init {
        #[arg(long)]
        force: bool,
    },
}

struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> Option<Self> {
        if !std::io::stdin().is_terminal() {
            return None;
        }
        enable_raw_mode().ok().map(|()| {
            set_raw_mode(true);
            Self
        })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        set_raw_mode(false);
        let _ = disable_raw_mode();
    }
}

fn resolve_config_path(explicit: Option<&std::path::Path>) -> ran_core::Result<PathBuf> {
    match explicit {
        Some(p) => Ok(p.to_path_buf()),
        None => {
            let cwd = std::env::current_dir()?;
            RanConfig::discover(&cwd)
        }
    }
}

fn cmd_plugins(
    registry: &PluginRegistry,
    explicit_config: Option<&std::path::Path>,
) -> ran_core::Result<i32> {
    println!("Registered plugins:");
    for (name, desc) in registry.list() {
        println!("  {name:<16} {desc}");
    }

    if let Ok(path) = resolve_config_path(explicit_config)
        && let Ok(cfg) = RanConfig::load(&path)
        && !cfg.plugins.is_empty()
    {
        println!("\nExternal plugins ({}):", path.display());
        for (name, spec) in &cfg.plugins {
            println!("  {name:<16} {}", spec.command);
        }
    }

    Ok(0)
}

fn cmd_graph(
    explicit_config: Option<&std::path::Path>,
    only: Option<&[String]>,
) -> ran_core::Result<i32> {
    let path = resolve_config_path(explicit_config)?;
    let cfg = RanConfig::load(&path)?;
    let graph = TargetGraph::build(&cfg, only)?;

    println!("Config: {}", path.display());
    println!("Startup waves (targets in the same wave run in parallel):");
    for (index, wave) in graph.startup_waves().iter().enumerate() {
        let details: Vec<String> = wave
            .iter()
            .map(|id| {
                let uses = cfg.targets.get(id).map(|t| t.uses.as_str()).unwrap_or("?");
                format!("{id} ({uses})")
            })
            .collect();
        println!("  wave {}: {}", index + 1, details.join(", "));
    }

    Ok(0)
}

fn cmd_init(force: bool) -> ran_core::Result<i32> {
    let dst = PathBuf::from(DEFAULT_CONFIG_NAME);
    if dst.exists() && !force {
        log_line(
            "ran",
            Tone::Yellow,
            format!("{DEFAULT_CONFIG_NAME} already exists (pass --force to overwrite)"),
        );
        return Ok(1);
    }

    let starter = r#"version = 1

[dev]
debounce_ms = 250

[targets.runtime]
uses = "rust-hotswap"
package = "my-bridge"
binary_name = "my-runtime-host"
launcher = "bridge/launcher.c"
watch = ["Cargo.toml", "crates/**"]
hotkey = "r"

[targets.macos]
uses = "xcode-macos"
depends_on = ["runtime"]
workspace = "macos/App.xcworkspace"
scheme = "App"
configuration = "UnsignedDebug"
watch = ["macos/App/**"]
env = { DEV_RUNTIME_HOST = "${targets.runtime.artifact}" }
hotkey = "b"
"#;

    std::fs::write(&dst, starter)?;
    log_line("ran", Tone::Green, format!("Created {DEFAULT_CONFIG_NAME}"));
    Ok(0)
}

async fn run_dev(cli: Cli, registry: PluginRegistry) -> ran_core::Result<i32> {
    let config_path = resolve_config_path(cli.config.as_deref())?;
    let use_tui = !cli.no_tui
        && !cli.once
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal();

    let mut session = RanSession::initialize(
        SessionOptions {
            config_path,
            only: cli.only,
            once: cli.once,
            launch: !cli.no_launch,
            quiet_app: cli.quiet_app,
            verbose: cli.verbose,
        },
        registry,
    )
    .await?;

    if use_tui {
        return run_dev_tui(session).await;
    }

    if !session.run_initial_build().await {
        session.shutdown().await;
        return Ok(1);
    }

    if cli.once {
        session.shutdown().await;
        return Ok(0);
    }

    let (control_tx, control_rx) = mpsc::unbounded_channel();
    let hotkeys = session.hotkeys();

    // Enter raw mode only after initial build waves finish, with CRLF-safe printing enabled.
    let _raw_guard = RawModeGuard::enter();
    if _raw_guard.is_some() {
        spawn_keyboard_loop(control_tx, hotkeys);
    }

    session.run_watch_loop(control_rx).await
}

/// Runs the dev session inside the full-screen viewer, which owns the keyboard.
async fn run_dev_tui(mut session: RanSession) -> ran_core::Result<i32> {
    let (control_tx, mut control_rx) = mpsc::unbounded_channel();
    let tui = tui::Tui::start(&session.target_ids(), session.hotkeys(), control_tx)?;

    if !session
        .run_initial_build_until(wait_for_quit(&mut control_rx))
        .await
    {
        session.shutdown().await;
        tui.finish(true);
        return Ok(1);
    }

    let result = session.run_watch_loop(control_rx).await;
    tui.finish(result.is_err());
    result
}

/// Resolves when the user asks to quit; other keys are ignored until the first build is done.
async fn wait_for_quit(rx: &mut mpsc::UnboundedReceiver<ControlCommand>) {
    while let Some(command) = rx.recv().await {
        if matches!(command, ControlCommand::Shutdown) {
            return;
        }
    }
}

fn spawn_keyboard_loop(tx: mpsc::UnboundedSender<ControlCommand>, hotkeys: Vec<(char, String)>) {
    std::thread::spawn(move || {
        loop {
            match event::poll(Duration::from_millis(150)) {
                Ok(true) => {
                    let Ok(Event::Key(key)) = event::read() else {
                        continue;
                    };
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
                    {
                        let _ = tx.send(ControlCommand::Shutdown);
                        break;
                    }
                    let KeyCode::Char(ch) = key.code else {
                        continue;
                    };
                    match ch {
                        'q' => {
                            let _ = tx.send(ControlCommand::Shutdown);
                            break;
                        }
                        'c' => {
                            let _ = tx.send(ControlCommand::ClearScreen);
                        }
                        'o' => {
                            let _ = tx.send(ControlCommand::RelaunchApps);
                        }
                        'f' => {
                            let _ = tx.send(ControlCommand::TriggerAll {
                                reason: "manual full rebuild".to_string(),
                            });
                        }
                        other => {
                            if let Some((_, target_id)) = hotkeys.iter().find(|(k, _)| *k == other)
                            {
                                let _ = tx.send(ControlCommand::TriggerTargets {
                                    targets: vec![target_id.clone()],
                                    reason: format!("manual rebuild ({target_id})"),
                                });
                            }
                        }
                    }
                }
                Ok(false) => {
                    if tx.is_closed() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
}
