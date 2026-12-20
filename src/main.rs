//! warpr: keyboard pointer control for wlroots Wayland compositors, in the manner of warpd.

#![forbid(unsafe_code)]

mod app;
mod config;
mod hints;
mod keys;
mod model;
mod render;
mod scene;

use std::path::PathBuf;

use clap::{ArgGroup, CommandFactory, Parser, ValueHint};
use clap_complete::Shell;

use crate::config::Config;
use crate::model::Start;

#[derive(Parser, Debug)]
#[command(version, about = "Keyboard pointer control for Wayland, after warpd")]
#[command(group(ArgGroup::new("mode").args(["normal", "hint", "grid", "screenshot"])))]
struct Cli {
    /// Move the pointer with the movement keys (the default).
    #[arg(long)]
    normal: bool,
    /// Jump to a hint, then continue in normal mode.
    #[arg(long)]
    hint: bool,
    /// Narrow a grid down to the target, then continue in normal mode.
    #[arg(long)]
    grid: bool,
    /// Trace a rectangle from the pointer and screenshot it (y or Y by default).
    #[arg(long)]
    screenshot: bool,
    /// Exit when the mode is done and print the point ("x y") instead of clicking. With
    /// --screenshot, print the geometry ("x,y wxh") instead of taking the picture.
    #[arg(long)]
    oneshot: bool,
    /// Config file (default: $XDG_CONFIG_HOME/warpr/config.toml).
    #[arg(short, long, value_hint = ValueHint::FilePath)]
    config: Option<PathBuf>,
    /// Print the full default config and exit.
    #[arg(long)]
    dump_config: bool,
    /// Check the config file and exit.
    #[arg(long)]
    check_config: bool,
    /// Print a completion script for this shell and exit.
    #[arg(long, value_name = "SHELL")]
    completions: Option<Shell>,
}

fn main() {
    let cli = Cli::parse();
    if let Some(shell) = cli.completions {
        clap_complete::generate(shell, &mut Cli::command(), "warpr", &mut std::io::stdout());
        return;
    }
    if cli.dump_config {
        print!(
            "{}",
            toml::to_string(&Config::default()).expect("the default config serializes")
        );
        return;
    }
    let config = match Config::load(cli.config.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("warpr: {e:#}");
            std::process::exit(255);
        }
    };
    if cli.check_config {
        // Building a model parses its key bindings; screenshot mode binds a few of its own.
        for start in [Start::Normal, Start::Screenshot] {
            if let Err(e) = model::Model::new(config.clone(), start, false, 100.0, 100.0, None) {
                eprintln!("warpr: {e:#}");
                std::process::exit(255);
            }
        }
        println!("config ok");
        return;
    }
    let start = if cli.hint {
        Start::Hint
    } else if cli.grid {
        Start::Grid
    } else if cli.screenshot {
        Start::Screenshot
    } else {
        Start::Normal
    };
    let code = match app::run(config, start, cli.oneshot) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("warpr: {e:#}");
            255
        }
    };
    std::process::exit(code);
}
