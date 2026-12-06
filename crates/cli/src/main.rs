fn main() {
    if std::env::args().any(|arg| arg == "--help" || arg == "-h") {
        println!("Usage: job-applier [--help]");
    }
}
