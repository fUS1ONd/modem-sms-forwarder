#![forbid(unsafe_code)]

use modem_sms_forwarder::{Config, Secrets, hilink};
use std::{env, fs, process::ExitCode};

fn run() -> Result<(), String> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let usage = "Использование: modem-sms-forwarder --version | check-modem --config <PATH> | check-config --config <PATH> --secrets-file <PATH>";
    match args.as_slice() {
        [flag] if flag == "--version" || flag == "-V" => {
            println!("modem-sms-forwarder {}", env!("CARGO_PKG_VERSION"));
        }
        [cmd, flag, path] if cmd == "check-modem" && flag == "--config" => {
            let input =
                fs::read_to_string(path).map_err(|_| "Не удалось прочитать --config как UTF-8")?;
            let config = Config::parse(&input)?;
            let start = std::time::Instant::now();
            let result = hilink::check(&config.modem.base_url);
            let elapsed = start.elapsed().as_millis();
            match result {
                Ok(report) => println!("modem=ok {report} duration_ms={elapsed}"),
                Err(reason) => {
                    return Err(format!("modem=error reason={reason} duration_ms={elapsed}"));
                }
            }
        }
        [cmd, first, first_val, second, second_val] if cmd == "check-config" => {
            let (config, secrets) = if first == "--config" && second == "--secrets-file" {
                (first_val, second_val)
            } else if second == "--config" && first == "--secrets-file" {
                (second_val, first_val)
            } else {
                return Err(usage.into());
            };
            let input = fs::read_to_string(config)
                .map_err(|_| "Не удалось прочитать --config как UTF-8")?;
            Config::parse(&input)?;
            Secrets::load(std::path::Path::new(secrets))?;
            println!("OK — конфигурация проверена");
        }
        _ => return Err(usage.into()),
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}
