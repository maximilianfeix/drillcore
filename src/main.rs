//! Command line of drillcore.

<<<<<<< HEAD
mod cleanup;
mod commands;
mod engine;
mod extract;
mod text;

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result, ensure};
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
    /// Image name, archive from `docker save`, OCI archive or OCI layout directory
    target: String,
    /// Where to look for the image. By default the first one that is installed
    #[arg(long)]
    engine: Option<engine::Engine>,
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
    cleanup::install();
    match run(Cli::parse()) {
        Ok(code) => code,
        // The reader of our output has seen enough, for example `head`.
        Err(e) if is_broken_pipe(&e) => ExitCode::SUCCESS,
        Err(e) => {
            complain(&format!("error: {e:#}"));
            ExitCode::from(2)
        }
    }
}

fn is_broken_pipe(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
}

/// Prints one line, so that names from the image cannot add lines of their own.
fn complain(message: &str) {
    // `eprintln` would panic if nobody reads the messages.
    let _ = writeln!(io::stderr(), "{}", text::printable(message));
}

fn open(source: Source) -> Result<Image> {
    let selection = Selection { platform: source.platform, name: source.image };
    let target = &source.target;
    let path = Path::new(target);
    let named_like_file = engine::looks_like_file(target);
    if source.engine.is_none() && (named_like_file || path.exists()) {
        let hint = || format!("{target} is a local file, use --engine for an image of that name");
        let image = archive::open(path, &selection);
        return if named_like_file { image } else { image.with_context(hint) };
    }
    let export = engine::save(target, source.engine)?;
    archive::open_file(export, &selection).with_context(|| format!("cannot use the export of {target}"))
}

fn model(image: &Image) -> Result<Model<'_>> {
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
            let model = model(&image)?;
            let printed = commands::report(&image, &model, top, json);
            let violations = commands::violations(&model, max_wasted, min_efficiency);
            violations.iter().for_each(|v| complain(&format!("limit exceeded: {v}")));
            if let Some(e) = printed.as_ref().err().filter(|e| !is_broken_pipe(e)) {
                complain(&format!("error: the report is incomplete: {e:#}"));
            }
            // The limits count even if nobody reads the report to its end.
            if !violations.is_empty() {
                return Ok(ExitCode::from(1));
            }
            printed?;
        }
        Command::Ls { source, path, layer, buried, by_size, json } => {
            let image = open(source)?;
            let options = commands::Listing { layer: layer_index(&image, layer)?, buried, by_size, json };
            if let Some(hint) = commands::ls(&image, &model(&image)?, &path, &options)? {
                complain(&hint);
            }
        }
        Command::Cat { source, path, layer } => {
            let image = open(source)?;
            commands::cat(&image, &model(&image)?, &path, layer_index(&image, layer)?)?;
        }
        Command::Extract { source, path, output, layer, force } => {
            let image = open(source)?;
            let layer = layer_index(&image, layer)?;
            let outcome = commands::extract(&image, &model(&image)?, &path, &output, layer, force)?;
            outcome.failed.iter().for_each(|error| complain(&format!("{error:#}")));
            complain(&format!("{} files written to {}", outcome.files, output.display()));
            if outcome.skipped > 0 {
                complain(&format!("{} links or special files skipped", outcome.skipped));
            }
            let hint = if outcome.existing > 0 { ", use --force to replace existing files" } else { "" };
            ensure!(outcome.failed.is_empty(), "the extraction is incomplete{hint}");
        }
    }
    Ok(ExitCode::SUCCESS)
||||||| 9b50cc2
fn main() -> Result<()> {
    let path = std::env::args_os().nth(1).context("usage: drillcore ARCHIVE")?;
    let image = archive::open(path.as_ref(), &Default::default())?;
    let model = Model::new(image.layers.iter().map(|l| l.entries.as_slice()));
    for layer in &image.layers {
        println!("{:>9} entries  {}", layer.entries.len(), layer.command.escape_debug());
    }
    println!(
        "{} buried files, {} of {} bytes wasted, {:.1} % efficient",
        model.buried().count(),
        model.wasted_bytes(),
        model.total_bytes(),
        model.efficiency() * 100.0
    );
    Ok(())
=======
fn main() -> Result<()> {
    let path = std::env::args_os().nth(1).context("usage: drillcore ARCHIVE")?;
    let image = archive::open(path.as_ref(), &Default::default())?;
    let model = Model::new(image.layers.iter().map(|l| l.entries.as_slice()))?;
    for layer in &image.layers {
        println!("{:>9} entries  {}", layer.entries.len(), layer.command.escape_debug());
    }
    println!(
        "{} buried files, {} of {} bytes wasted, {:.1} % efficient",
        model.buried().count(),
        model.wasted_bytes(),
        model.total_bytes(),
        model.efficiency() * 100.0
    );
    Ok(())
>>>>>>> feat/2-visibility-model
}
