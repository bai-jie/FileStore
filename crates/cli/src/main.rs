//! 命令行：只调用核心库，不含业务逻辑。
//!
//! - `cli`：命令的定义。`commands`：各条命令的执行。`open`：按需要打开元数据库和存储位置。
//! - `daemon`、`serve`：常驻进程（serve、mount）；`client`：发现常驻进程时把命令转给它；
//!   `remote`：两者之间的本地协议；`mounts`：挂载管理。
//! - `files`、`blob`：文件和 blob 命令。

use std::process::ExitCode;

mod blob;
mod cli;
mod client;
mod commands;
mod daemon;
mod files;
mod mounts;
mod open;
mod remote;
mod serve;

use clap::Parser;

use cli::Cli;
use commands::run;
use open::default_db_path;

fn main() -> ExitCode {
    let mut cli = Cli::parse();
    if cli.db.is_none() {
        cli.db = default_db_path();
    }
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("错误：{msg}");
            ExitCode::FAILURE
        }
    }
}
