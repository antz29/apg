//! The `bicepfrontend` binary: a thin wrapper over the library crate, which owns the Bicep
//! scanner. Run it with `bicepfrontend <dir> [--id-prefix <p>] [--cache-dir <d>]
//! [--cache-key <k>] [exclude...]`; it self-walks the whole tree under `<dir>`, claiming
//! every `.bicep`/`.bicepparam` source. A failed run ends stderr with one
//! `bicepfrontend: <reason>` line and exits non-zero.

fn main() {
    bicepfrontend::diag::install_panic_hook();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(message) = bicepfrontend::scan::run(&args) {
        eprintln!("bicepfrontend: {message}");
        std::process::exit(1);
    }
}
