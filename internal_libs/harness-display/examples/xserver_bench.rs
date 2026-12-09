//! Benchmark our X server the way `specs/harness-display.md` §8 asks: the same operations `Xvfb` is
//! measured on, so the two can be compared.
//!
//! What it measures, all at 1280×800 like the spec's budget:
//!
//! * **startup** — building the backend (fonts and all) to the server answering;
//! * **idle CPU** — the session's whole cost over three seconds, with no viewer and with one
//!   subscribed (the publisher only works for a reader), as a percentage of one core;
//! * **paint to frame** — the wall time from starting `xsetroot -solid` to the pixel being visible
//!   in a published frame, which is the number a viewer feels: client, server and publisher;
//! * **encode** — how long the RFB session takes to turn a full frame into its update.
//!
//! Run it as `cargo run --release -p harness-display --example xserver_bench -- [iterations]`. The
//! Xvfb half of the comparison is `temp/harness-display-bench/xvfb_bench.sh`, which performs the
//! same operations against `Xvfb -fbdir` and prints the same fields.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use harness_display::xserver::XServer;

fn main() {
    let iterations: u32 = std::env::args().nth(1).and_then(|value| value.parse().ok()).unwrap_or(20);
    const WIDTH: u16 = 1280;
    const HEIGHT: u16 = 800;

    let display = free_display();
    let socket = PathBuf::from(format!("/tmp/.X11-unix/X{display}"));
    let started = Instant::now();
    let mut server = XServer::start_at(&socket, display, WIDTH, HEIGHT).expect("our X server starts");
    let startup = started.elapsed();
    println!("backend=harness size={WIDTH}x{HEIGHT} display=:{display}");
    println!("startup_ms={:.2}", ms(startup));

    // The publisher only snapshots while somebody is subscribed, so "idle with a viewer" is the
    // honest idle cost of a screen somebody is watching.
    println!("idle_cpu_percent_no_viewer={:.2}", idle_cpu_percent(Duration::from_secs(3), || {}));
    let _viewer = server.source();
    println!(
        "idle_cpu_percent_with_viewer={:.2}",
        idle_cpu_percent(Duration::from_secs(3), || {})
    );

    // Paint to frame: a real client fills the root, and we wait for the publisher to hand it over.
    let mut samples = Vec::with_capacity(iterations as usize);
    for index in 0..iterations {
        let colour = 0x0010_0000u32 + (index as u32 * 0x0001_0000) % 0x00f0_0000;
        let (red, green, blue) = ((colour >> 16) & 0xff, (colour >> 8) & 0xff, colour & 0xff);
        let viewer = server.source();
        let before = viewer.latest().seq;
        let painting = Instant::now();
        let status = Command::new("xsetroot")
            .arg("-display")
            .arg(format!(":{display}"))
            .arg("-solid")
            .arg(format!("#{red:02x}{green:02x}{blue:02x}"))
            .status()
            .expect("xsetroot runs");
        assert!(status.success(), "xsetroot failed");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let frame = viewer.latest();
            if frame.seq > before && frame.pixel(640, 400) == colour {
                break;
            }
            assert!(Instant::now() < deadline, "the frame never arrived");
            std::thread::sleep(Duration::from_millis(1));
        }
        samples.push(painting.elapsed());
    }
    samples.sort();
    println!(
        "paint_to_frame_ms p50={:.2} p95={:.2} max={:.2}",
        ms(samples[samples.len() / 2]),
        ms(samples[samples.len() * 95 / 100]),
        ms(samples[samples.len() - 1]),
    );

    // What one full-screen update costs the publisher to produce: the snapshot is a clone of the
    // screen's pixels (1280×800×4), which is the per-frame cost while a viewer is watching.
    let frames = 60;
    let reading = Instant::now();
    for index in 0..frames {
        // Damage first (a snapshot with nothing changed is free by design), then the clone the
        // publisher hands to a viewer: 1280×800×4 bytes.
        let _ = server.with_screen(|screen| {
            screen.fill(0, 0, 1, 1, 0x0000_1000 + index as u32);
            screen.snapshot()
        });
    }
    println!("full_frame_snapshot_ms={:.3}", ms(reading.elapsed()) / f64::from(frames));

    server.stop();
    let _ = std::fs::remove_file(&socket);
}

/// The process's own CPU time (user + system) in milliseconds, from `/proc/self/stat`.
fn cpu_ms() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").expect("our own stat");
    // The comm field can contain spaces and brackets, so the fields are counted from the last ')'.
    let tail = &stat[stat.rfind(')').expect("a comm field") + 2..];
    let fields: Vec<&str> = tail.split_whitespace().collect();
    // utime and stime are fields 14 and 15 of the whole line, i.e. 12 and 13 after the comm.
    let utime: f64 = fields[11].parse().unwrap_or(0.0);
    let stime: f64 = fields[12].parse().unwrap_or(0.0);
    let ticks = 100.0; // USER_HZ on every Linux that runs this
    (utime + stime) * 1000.0 / ticks
}

/// CPU burned over `window`, as a percentage of one core, while running `body` on another thread.
fn idle_cpu_percent(window: Duration, body: impl FnOnce() + Send + 'static) -> f64 {
    let before = cpu_ms();
    let started = Instant::now();
    let worker = std::thread::spawn(body);
    std::thread::sleep(window);
    let elapsed = started.elapsed();
    let _ = worker.join();
    let used = cpu_ms() - before;
    100.0 * used / ms(elapsed)
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// A display number whose socket nobody else has.
fn free_display() -> u32 {
    (70..=99)
        .find(|number| !std::path::Path::new(&format!("/tmp/.X11-unix/X{number}")).exists())
        .expect("a free display number")
}
