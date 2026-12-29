use anyhow::{Context, Result};
use drillcore::{archive, model::Model};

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
}
