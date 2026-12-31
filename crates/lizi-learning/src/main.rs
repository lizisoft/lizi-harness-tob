use clap::{Parser, Subcommand};
use lizi_learning::flow;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "lizi-learn", about = "Learn and validate a local inquiry workflow")]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Probe {
        #[arg(long)]
        run: PathBuf,
    },
    Train {
        #[arg(long)]
        run: PathBuf,
        #[arg(long)]
        history: PathBuf,
    },
    Trial {
        #[arg(long)]
        run: PathBuf,
        #[arg(long)]
        day: String,
        #[arg(long)]
        input: PathBuf,
    },
    Compare {
        #[arg(long)]
        run: PathBuf,
        #[arg(long)]
        day: String,
        #[arg(long)]
        reference: PathBuf,
    },
    Answer {
        #[arg(long)]
        run: PathBuf,
        #[arg(long)]
        day: String,
        #[arg(long)]
        answer: String,
    },
    RecoverQuestion {
        #[arg(long)]
        run: PathBuf,
        #[arg(long)]
        day: String,
        #[arg(long)]
        question: String,
    },
    Approve {
        #[arg(long)]
        run: PathBuf,
    },
    Reuse {
        #[arg(long)]
        run: PathBuf,
        #[arg(long)]
        input: PathBuf,
    },
    Status {
        #[arg(long)]
        run: PathBuf,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let result = match Arguments::parse().command {
        Command::Probe { run } => flow::probe(&run).await,
        Command::Train { run, history } => flow::train(&run, &history).await,
        Command::Trial { run, day, input } => flow::trial(&run, &day, &input).await,
        Command::Compare { run, day, reference } => flow::compare(&run, &day, &reference).await,
        Command::Answer { run, day, answer } => flow::answer(&run, &day, &answer).await,
        Command::RecoverQuestion { run, day, question } => flow::recover_question(&run, &day, &question),
        Command::Approve { run } => flow::approve(&run),
        Command::Reuse { run, input } => flow::reuse(&run, &input).await,
        Command::Status { run } => flow::status(&run),
    }?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}
