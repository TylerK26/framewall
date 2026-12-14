fn main() {
    std::process::exit(framewall::run(std::env::args().skip(1).collect()));
}
