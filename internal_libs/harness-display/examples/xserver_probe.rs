//! A development probe for the X server: **run a real client against our server and look at the
//! frame it produced**.
//!
//! This is how the drawing milestones (S1b, S2, S4) are measured by eye and by number: the client is
//! any X program, the output is a PPM plus a short summary (lit pixels, their bounding box, how many
//! frames the publisher sent and how much damage the last one carried).
//!
//! ```text
//! cargo run -p harness-display --example xserver_probe -- \
//!     --size 800x600 --out temp/xclock.ppm --wait 1500 -- xclock -geometry 400x400
//! ```
//!
//! It uses `/tmp/.X11-unix/X<n>` like any other client, so it borrows a free display number and
//! removes the socket when it is done. Nothing external runs: the server is a thread of this process.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use harness_display::xserver::XServer;

fn main() {
    // `RUST_LOG=yserver_core=debug` (or `=trace`) turns on the vendored core's own request tracing:
    // every request the client sends and every reply the backend produces, in order. This is the
    // instrument that says *why* a client drew nothing.
    let _ = env_logger::builder().format_timestamp_secs().try_init();

    let mut size = (800u16, 600u16);
    let mut out: Option<PathBuf> = None;
    let mut wait = Duration::from_millis(1500);
    let mut args = std::env::args().skip(1).collect::<Vec<_>>();

    while let Some(arg) = args.first().cloned() {
        match arg.as_str() {
            "--size" => {
                args.remove(0);
                let value = args.remove(0);
                let (w, h) = value.split_once('x').expect("--size WxH");
                size = (w.parse().expect("width"), h.parse().expect("height"));
            }
            "--out" => {
                args.remove(0);
                out = Some(PathBuf::from(args.remove(0)));
            }
            "--wait" => {
                args.remove(0);
                wait = Duration::from_millis(args.remove(0).parse().expect("--wait ms"));
            }
            "--" => {
                args.remove(0);
                break;
            }
            _ => break,
        }
    }
    assert!(!args.is_empty(), "usage: xserver_probe [--size WxH] [--out file.ppm] [--wait ms] -- <client> [args…]");

    let display = free_display();
    let socket = PathBuf::from(format!("/tmp/.X11-unix/X{display}"));
    let mut server = XServer::start_at(&socket, display, size.0, size.1).expect("our X server starts");
    // Subscribe before the client starts: a viewer is what makes the publisher work, and this way
    // the frame we look at is the newest one the client caused.
    let source = server.source();

    println!("server on :{display} at {} ({}x{})", socket.display(), size.0, size.1);
    let mut child = Command::new(&args[0])
        .args(&args[1..])
        .env("DISPLAY", format!(":{display}"))
        .spawn()
        .expect("the client starts");

    let started = Instant::now();
    let mut frames = 0u64;
    let mut last_seq = 0u64;
    while started.elapsed() < wait {
        std::thread::sleep(Duration::from_millis(50));
        let seq = source.latest().seq;
        if seq != last_seq {
            frames += 1;
            last_seq = seq;
        }
        if let Some(status) = child.try_wait().expect("the client is waitable") {
            println!("client exited early with {status} after {:?}", started.elapsed());
            break;
        }
    }
    let frame = source.latest();
    let _ = child.kill();
    let _ = child.wait();

    // A summary of what actually reached the frame.
    let mut lit = 0u64;
    let mut bbox: Option<(u16, u16, u16, u16)> = None;
    for y in 0..frame.height {
        for x in 0..frame.width {
            if frame.pixel(x, y) != 0 {
                lit += 1;
                bbox = Some(match bbox {
                    None => (x, y, x, y),
                    Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                });
            }
        }
    }
    let total = u64::from(frame.width) * u64::from(frame.height);
    println!(
        "frames published: {frames} (last seq {}), damage rects: {}, lit pixels: {lit}/{total} ({:.1}%)",
        frame.seq,
        frame.damage.len(),
        100.0 * lit as f64 / total as f64,
    );
    match bbox {
        Some((x0, y0, x1, y1)) => println!(
            "lit bounding box: {x0},{y0} .. {x1},{y1} ({}x{})",
            x1 - x0 + 1,
            y1 - y0 + 1
        ),
        None => println!("nothing was drawn"),
    }

    if let Some(out) = out {
        write_ppm(&out, &frame);
        println!("wrote {}", out.display());
    }

    server.stop();
}

/// Write the frame as a binary PPM (P6), the format `import`/ImageMagick reads without a plugin.
fn write_ppm(path: &Path, frame: &harness_display::Frame) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut file = std::fs::File::create(path).expect("the output file is writable");
    write!(file, "P6\n{} {}\n255\n", frame.width, frame.height).expect("header");
    let mut rgb = Vec::with_capacity(usize::from(frame.width) * usize::from(frame.height) * 3);
    for y in 0..frame.height {
        for x in 0..frame.width {
            let pixel = frame.pixel(x, y);
            rgb.push((pixel >> 16) as u8);
            rgb.push((pixel >> 8) as u8);
            rgb.push(pixel as u8);
        }
    }
    file.write_all(&rgb).expect("pixels");
}

/// A display number whose socket nobody is using.
fn free_display() -> u32 {
    (60..=99)
        .find(|number| !Path::new(&format!("/tmp/.X11-unix/X{number}")).exists())
        .expect("a free display number")
}
