//! ccduo — two mice, two cursors (Linux/Wayland port of CharaChorder CC-Duo).

mod accel;
mod app;
mod ball;
mod config;
mod core;
mod devices;
mod gestures;
mod ghost;
mod inject;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about = "Two mice, two cursors — CharaChorder CC-Duo for Linux/Wayland")]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the daemon.
    Run {
        /// Config file (default: $XDG_CONFIG_HOME/ccduo/config.toml).
        #[arg(short, long)]
        config: Option<PathBuf>,
    },
    /// Send a command to the running daemon, e.g. `toggle-split`, `status`.
    Ctl {
        #[arg(required = true, trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// List mice / F-key keyboards with their stable /dev/input/by-id paths.
    ListDevices,
    /// Print the effective default config.
    DefaultConfig,
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    match Cli::parse().cmd {
        Command::Run { config } => app::run(config.unwrap_or_else(config::default_path)),
        Command::Ctl { args } => {
            let sock = app::socket_path();
            let mut s = std::os::unix::net::UnixStream::connect(&sock)
                .with_context(|| format!("connecting {} (daemon running?)", sock.display()))?;
            writeln!(s, "{}", args.join(" "))?;
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line)?;
            let line = line.trim();
            println!("{line}");
            if line.starts_with("err") {
                std::process::exit(1);
            }
            Ok(())
        }
        Command::ListDevices => {
            devices::list();
            Ok(())
        }
        Command::DefaultConfig => {
            print!("{}", include_str!("../config.example.toml"));
            Ok(())
        }
    }
}
