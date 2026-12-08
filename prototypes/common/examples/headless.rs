//! The core with no window: what the prototypes cost before they draw
//! anything. `measure.sh` runs it as the `core` row.

fn main() {
    let options = comrade_proto::Options::from_args();
    let _core = comrade_proto::Core::start(&options, |_| {}).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    loop {
        std::thread::park();
    }
}
