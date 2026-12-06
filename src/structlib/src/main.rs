//! The `structfrontend` binary: a thin wrapper over the library crate, which
//! owns the structural scanner's module tree and crate-internal API. It walks
//! the whole scan root itself, claiming the tracked text/config/packaging files
//! the code frontends don't claim; it takes no module or target list. Run it
//! with `structfrontend <dir> [--stream <id>] [--id-prefix <p>] [--cache-dir
//! <dir>] [--cache-key <key>] [exclude...]`.

fn main() {
    structfrontend::main();
}
