use anyhow::{Context, Result};

fn main() -> Result<()> {
    let path = std::env::args_os().nth(1).context("usage: drillcore ARCHIVE")?;
    let image = drillcore::archive::open(path.as_ref(), &Default::default())?;
    for layer in &image.layers {
        println!("{:>9} files  {}", layer.entries.len(), layer.command);
    }
    Ok(())
}
