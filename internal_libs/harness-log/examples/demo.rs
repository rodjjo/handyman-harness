//! A tiny runnable demo of the `harness-log` output format.
//!
//! Run it with:
//!
//! ```sh
//! cargo run -p harness-log --example demo
//! ```

fn main() {
    // Level resolved from the config in the real app; here we just pick one.
    harness_log::init(harness_log::LogLevel::Debug)
        .expect("initialize the harness logger");

    harness_log::info("harness-core", "turn processed");
    harness_log::warn("harness-client", "slow agent response");
    harness_log::error("harness-httpd", "failed to serve request");
    harness_log::debug("harness-filesystem-tools", "reading path: temp/config.yml");
    harness_log::trace("harness-core", "this trace line is hidden at Debug level");
}
