//! GSC's calibration (its relocalization confidence) for a premap the GSC premap step made before it wrote one:
//! `cargo run --release -p mapping --example premap_calibration -- <recording> [map, default v1]`, written into it in place.
use std::path::Path;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = Path::new(args.first().expect("usage: premap_calibration <recording> [map]"));
    let map = args.get(1).map_or("v1", String::as_str);
    let started = std::time::Instant::now();
    let options = Default::default();
    let c = mapping::premap::calibrate_existing(path, map, &options, mapping::pipeline::now())?;
    println!("{}: {}, {:.1} s", path.display(), c.describe(mapping::premap::accept_bar(&options)), started.elapsed().as_secs_f64());
    Ok(())
}
