//! Command line of drillcore.

mod commands;
mod extract;
mod text;

use std::{io, path::PathBuf, process::ExitCode};

use anyhow::{Result, ensure};
use clap::{Args, Parser, Subcommand};
use drillcore::{
    archive::{self, Image, Selection},
    model::Model,
};

/// Explore container images layer by layer, including the files a later layer deleted
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Source {
    /// Archive from `docker save`, OCI archive or OCI layout directory
    target: PathBuf,
    /// Image to use if the archive has several, for example nginx:latest
    #[arg(long, value_name = "NAME")]
    image: Option<String>,
    /// Platform to use if there are several, for example linux/arm64
    #[arg(long, value_name = "OS/ARCH")]
    platform: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Show the layers and what they waste, or check limits in CI
    Report {
        #[command(flatten)]
        source: Source,
        /// Print JSON
        #[arg(long)]
        json: bool,
        /// Number of wasted files to list
        #[arg(long, value_name = "N", default_value_t = 10)]
        top: usize,
        /// Exit with code 1 if more is wasted, for example 20MB
        #[arg(long, value_name = "SIZE", value_parser = text::parse_size)]
        max_wasted: Option<u64>,
        /// Exit with code 1 if the efficiency is lower, for example 95
        #[arg(long, value_name = "PERCENT", value_parser = text::parse_percent)]
        min_efficiency: Option<f64>,
    },
    /// List files
    Ls {
        #[command(flatten)]
        source: Source,
        /// File or directory in the image
        #[arg(default_value = "/")]
        path: String,
        /// List what this layer contains, visible or not
        #[arg(long, value_name = "N")]
        layer: Option<usize>,
        /// List only files that ship with the image but are not visible
        #[arg(long)]
        buried: bool,
        /// Largest files first
        #[arg(long)]
        by_size: bool,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Print a file
    Cat {
        #[command(flatten)]
        source: Source,
        /// File in the image
        path: String,
        /// Take the file from this layer, even if a later layer deleted it
        #[arg(long, value_name = "N")]
        layer: Option<usize>,
    },
    /// Copy files or directories out of the image. Symbolic links are skipped
    Extract {
        #[command(flatten)]
        source: Source,
        /// File or directory in the image, `/` for everything
        path: String,
        /// Directory to write to
        #[arg(short, long, value_name = "DIR", default_value = ".")]
        output: PathBuf,
        /// Take the files from this layer, even if a later layer deleted them
        #[arg(long, value_name = "N")]
        layer: Option<usize>,
        /// Replace existing files
        #[arg(long)]
        force: bool,
    },
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        // The reader of our output has seen enough, for example `head`.
        Err(e) if e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) => {
            ExitCode::SUCCESS
        }
        Err(e) => {
            complain(&format!("error: {e:#}"));
            ExitCode::from(2)
        }
    }
}

fn complain(message: &str) {
    for line in message.lines() {
        eprintln!("{}", text::printable(line));
    }
}

fn open(source: Source) -> Result<Image> {
    archive::open(&source.target, &Selection { platform: source.platform, name: source.image })
}

fn model(image: &Image) -> Model<'_> {
    Model::new(image.layers.iter().map(|l| l.entries.as_slice()))
}

/// Layers are counted from 1 for people.
fn layer_index(image: &Image, number: Option<usize>) -> Result<Option<usize>> {
    let count = image.layers.len();
    ensure!(number.is_none_or(|n| (1..=count).contains(&n)), "the image has layers 1 to {count}");
    Ok(number.map(|n| n - 1))
}

fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::Report { source, json, top, max_wasted, min_efficiency } => {
            let image = open(source)?;
            let model = model(&image);
            commands::report(&image, &model, top, json)?;
            let violations = commands::violations(&model, max_wasted, min_efficiency);
            violations.iter().for_each(|v| complain(&format!("limit exceeded: {v}")));
            return Ok(if violations.is_empty() { ExitCode::SUCCESS } else { ExitCode::from(1) });
        }
        Command::Ls { source, path, layer, buried, by_size, json } => {
            let image = open(source)?;
            let options = commands::Listing { layer: layer_index(&image, layer)?, buried, by_size, json };
            commands::ls(&image, &model(&image), &path, &options)?;
        }
        Command::Cat { source, path, layer } => {
            let image = open(source)?;
            commands::cat(&image, &model(&image), &path, layer_index(&image, layer)?)?;
        }
        Command::Extract { source, path, output, layer, force } => {
            let image = open(source)?;
            let layer = layer_index(&image, layer)?;
            let outcome = commands::extract(&image, &model(&image), &path, &output, layer, force)?;
            for (path, error) in &outcome.failed {
                complain(&format!("/{path}: {error:#}"));
            }
            eprintln!("{} files written to {}", outcome.files, output.display());
            if outcome.skipped > 0 {
                eprintln!("{} links or special files skipped", outcome.skipped);
            }
            ensure!(outcome.failed.is_empty(), "{} files could not be written", outcome.failed.len());
        }
    }
    Ok(ExitCode::SUCCESS)
}
