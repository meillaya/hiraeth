use anyhow::{Result, bail};
use hiraeth_migrate::{MigrationConfig, VerifyConfig};
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("hiraeth-migrate: {error:#}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<ExitCode> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|arg| arg == "--help" || arg == "-h") {
        usage();
        return Ok(ExitCode::SUCCESS);
    }

    let mut postgres_url = None;
    let mut db = None;
    let mut verify_only = false;
    let mut report_path = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let (name, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(name, value)| (name, Some(value)));
        match name {
            "--postgres-url" => {
                postgres_url = Some(take_value(&args, &mut index, inline, name)?);
            }
            "--db" => {
                db = Some(PathBuf::from(take_value(&args, &mut index, inline, name)?));
            }
            "--report" => {
                report_path = Some(PathBuf::from(take_value(&args, &mut index, inline, name)?));
            }
            "--verify-only" => {
                if inline.is_some() {
                    bail!("--verify-only does not take a value");
                }
                verify_only = true;
            }
            other => bail!("unknown argument {other:?}; try --help"),
        }
        index += 1;
    }

    let db = db.ok_or_else(|| anyhow::anyhow!("missing required --db <sqlite>"))?;
    let url = hiraeth_migrate::postgres_url(postgres_url)?;

    if verify_only {
        let report = hiraeth_migrate::run_verification(&VerifyConfig {
            postgres_url: url,
            db_path: db,
        })?;
        let json = serde_json::to_string_pretty(&report)?;
        println!("{json}");
        if let Some(path) = report_path {
            std::fs::write(&path, &json)?;
        }
        eprintln!("{}", hiraeth_migrate::verify::summary_line(&report));
        return Ok(if report.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        });
    }

    let summary = hiraeth_migrate::run_migration(&MigrationConfig {
        postgres_url: url,
        db_path: db,
    })?;
    let json = serde_json::to_string_pretty(&summary)?;
    println!("{json}");
    if let Some(path) = report_path {
        std::fs::write(&path, &json)?;
    }
    Ok(ExitCode::SUCCESS)
}

fn take_value(
    args: &[String],
    index: &mut usize,
    inline: Option<&str>,
    name: &str,
) -> Result<String> {
    if let Some(value) = inline {
        if value.is_empty() {
            bail!("{name} is empty");
        }
        return Ok(value.to_string());
    }
    *index += 1;
    let Some(value) = args.get(*index) else {
        bail!("{name} requires a value");
    };
    if value.is_empty() {
        bail!("{name} is empty");
    }
    Ok(value.clone())
}

fn usage() {
    println!(
        "\
hiraeth-migrate — one-shot streaming Postgres -> SQLite canonical migration

USAGE:
    hiraeth-migrate --db <sqlite> [--postgres-url <url>] [options]
    hiraeth-migrate --verify-only --db <sqlite> [--postgres-url <url>]

OPTIONS:
    --postgres-url <url>   Postgres URL (default: DATABASE_URL)
    --db <sqlite>          Target SQLite database (required)
    --verify-only          Compare canonical data instead of migrating
    --report <path>        Also write the JSON report to this path
    -h, --help             Show this help

The migration preserves Postgres UUIDs, slugs, epoch-day dates, Unix-second
timestamps, JSON columns, contributor positions, and reconstructs the public
slugs/is_book flags with hiraeth-store's own backfill function.
"
    );
}
