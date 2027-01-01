#![forbid(unsafe_code)]

mod service;

use modem_sms_forwarder::{
    Config, Secrets, hilink,
    telegram::{self, DeliveryError},
};
use std::{env, ffi::OsString, fs, path::Path, process::ExitCode};

fn parse_config_and_secrets<'a>(
    first: &'a OsString,
    first_val: &'a OsString,
    second: &'a OsString,
    second_val: &'a OsString,
    usage: &str,
) -> Result<(Config, Secrets), String> {
    let (config_path, secrets_path) = if first == "--config" && second == "--secrets-file" {
        (first_val, second_val)
    } else if second == "--config" && first == "--secrets-file" {
        (second_val, first_val)
    } else {
        return Err(usage.into());
    };
    let input =
        fs::read_to_string(config_path).map_err(|_| "Не удалось прочитать --config как UTF-8")?;
    let config = Config::parse(&input)?;
    let secrets = Secrets::load(Path::new(secrets_path))?;
    Ok((config, secrets))
}

fn run() -> Result<(), String> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let usage = "Использование: modem-sms-forwarder --version | run --config <PATH> --secrets-file <PATH> | check-modem --config <PATH> | check-config --config <PATH> --secrets-file <PATH> | test-telegram --config <PATH> --secrets-file <PATH>";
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
        [cmd, first, first_val, second, second_val] if cmd == "run" => {
            service::install_panic_handler();
            let (config, secrets) = parse_config_and_secrets(
                first, first_val, second, second_val, usage,
            )
            .map_err(|error| {
                let diagnostic = if error.starts_with("Неизвестный параметр") {
                    "Неизвестный параметр TOML"
                } else {
                    &error
                };
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "event":"startup", "version":env!("CARGO_PKG_VERSION"), "config":"invalid",
                        "level":"error", "error":diagnostic
                    })
                );
                service::failure("configuration")
            })?;
            service::run(config, secrets)?;
        }
        [cmd, first, first_val, second, second_val] if cmd == "check-config" => {
            parse_config_and_secrets(first, first_val, second, second_val, usage)?;
            println!("OK — конфигурация проверена");
        }
        [cmd, first, first_val, second, second_val] if cmd == "test-telegram" => {
            let (config, secrets) =
                parse_config_and_secrets(first, first_val, second, second_val, usage)?;
            let start = std::time::Instant::now();
            let result = telegram::send_test(&config.telegram, &secrets);
            let elapsed = start.elapsed().as_millis();
            match result {
                Ok(()) => println!("telegram=ok duration_ms={elapsed}"),
                Err(DeliveryError::RateLimited {
                    retry_after: Some(secs),
                }) => {
                    return Err(format!(
                        "telegram=error reason=rate_limited retry_after={secs} duration_ms={elapsed}"
                    ));
                }
                Err(err) => {
                    return Err(format!(
                        "telegram=error reason={} duration_ms={elapsed}",
                        err.code()
                    ));
                }
            }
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
