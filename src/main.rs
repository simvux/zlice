use std::{
    io::{self, Write},
    path::PathBuf,
};
use tokio::sync::mpsc;

mod engine;
mod parser;
mod ui;

struct Options {
    file: PathBuf,
}

impl Options {
    fn parse() -> Self {
        use bpaf::Parser;
        use bpaf::*;

        let file = positional::<PathBuf>("FILE").help("executable file");

        construct!(Options { file }).to_options().run()
    }
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let opts = Options::parse();

    let (to_engine, for_engine) = mpsc::channel(100);
    let (to_ui, for_ui) = mpsc::channel(1);

    tokio::spawn(async move {
        let mut ui = ui::UI::init(io::stdout(), for_ui, to_engine).unwrap();
        ui.main_loop().await
    });

    let engine = engine::Engine::new(opts.file.clone(), for_engine, to_ui);
    let engine_set = tokio::task::LocalSet::new();
    engine_set.spawn_local(tokio::spawn(engine.run()));

    engine_set.await;

    Ok(())
}

fn debug<F: std::fmt::Display>(text: F) {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .read(true)
        .append(true)
        .create(true)
        .open("/tmp/zlice-debug-file.txt")
        .unwrap();
    writeln!(file, "{}", text).unwrap();
    file.flush().unwrap();
}
