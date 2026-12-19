#[cfg(target_os = "linux")]
mod linux {
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::ExitCode;

    use clap::{Parser, Subcommand};
    use log::Level;
    use moblink_rust::lend::command::{self, Files};
    use moblink_rust::lend::{settings, status};

    /// Lends this box's modems to Moblink streams on its network
    #[derive(Parser)]
    #[command(name = "moblink-lend", version)]
    struct Args {
        #[command(subcommand)]
        command: Command,

        #[arg(long, global = true, hide = true, default_value = settings::DEFAULT_PATH)]
        settings: PathBuf,

        #[arg(long, global = true, hide = true, default_value = status::DEFAULT_PATH)]
        status: PathBuf,
    }

    #[derive(Subcommand)]
    enum Command {
        /// Ask for password, streams and modems, save them and start lending
        Setup {
            /// auto, or addresses separated by spaces
            #[arg(long)]
            streams: Option<String>,
            /// all, or names from `moblink-lend modems` separated by spaces
            #[arg(long)]
            modems: Option<String>,
        },
        /// Show per modem whether data really flows
        Status {
            #[arg(long)]
            json: bool,
        },
        /// Start lending
        On,
        /// Stop lending, also after a restart
        Off,
        /// List what can be lent
        Modems {
            #[arg(long)]
            json: bool,
        },
        /// Test the settings file
        Check,
        /// What the service runs
        #[command(hide = true)]
        Run,
    }

    #[tokio::main]
    pub async fn main() -> ExitCode {
        let args = Args::parse();
        let files = Files {
            settings: args.settings,
            status: args.status,
        };
        match args.command {
            Command::Setup { streams, modems } => files.setup(streams, modems),
            Command::Status { json } => files.status(json),
            Command::On => files.switch(true),
            Command::Off => files.switch(false),
            Command::Modems { json } => command::modems(json),
            Command::Check => files.check(),
            Command::Run => {
                log_to_journal();
                files.run().await
            }
        }
    }

    /// The journal has its own time stamps and reads the level from `<n>`.
    fn log_to_journal() {
        env_logger::Builder::new()
            .parse_filters("warn,moblink_rust::lend=info")
            .format(|out, record| {
                let level = match record.level() {
                    Level::Error => 3,
                    Level::Warn => 4,
                    _ => 6,
                };
                writeln!(out, "<{level}>{}", record.args())
            })
            .init();
    }
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("moblink-lend runs on Linux only");
    std::process::ExitCode::FAILURE
}
