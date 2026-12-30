//! ストレージの健全性を集める常駐しないヘルパー(systemd の timer から root で動かす)。

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    std::process::exit(miharashi_storage_health::cli::run(&args));
}
