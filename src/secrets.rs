use std::{fmt, fs::File, io::Read, path::Path};

pub struct SecretString(String);

impl SecretString {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug)]
pub struct ProxyCredentials {
    pub username: SecretString,
    pub password: SecretString,
}

#[derive(Debug)]
pub struct Secrets {
    pub telegram_bot_token: SecretString,
    pub proxy_credentials: Option<ProxyCredentials>,
}

impl Secrets {
    pub fn load(path: &Path) -> Result<Self, String> {
        let unavailable = "--secrets-file требует доступный обычный файл с правами 0600";
        let mut options = File::options();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Открытие FIFO без писателя не должно блокировать проверку.
            options.custom_flags(libc::O_NONBLOCK);
        }
        let mut file = options.open(path).map_err(|_| unavailable)?;
        let metadata = file.metadata().map_err(|_| unavailable)?;
        if !metadata.is_file() {
            return Err(unavailable.into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o777 != 0o600 {
                return Err(unavailable.into());
            }
        }
        let mut input = String::new();
        file.read_to_string(&mut input)
            .map_err(|_| "Не удалось прочитать --secrets-file как UTF-8")?;
        Self::parse(&input)
    }

    pub fn parse(input: &str) -> Result<Self, String> {
        let (mut token, mut username, mut password) = (None, None, None);
        for (index, line) in input.lines().enumerate() {
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            let invalid = || {
                format!(
                    "--secrets-file содержит неверную запись в строке {}",
                    index + 1
                )
            };
            let (key, value) = line.split_once('=').ok_or_else(invalid)?;
            let (slot, valid) = match key {
                "TELEGRAM_BOT_TOKEN" => (&mut token, valid_token(value)),
                "SOCKS5_USERNAME" => (&mut username, valid_credential(value)),
                "SOCKS5_PASSWORD" => (&mut password, valid_credential(value)),
                _ => return Err(invalid()),
            };
            if slot.is_some() {
                return Err(format!("Повтор параметра {key}"));
            }
            if !valid {
                return Err(format!("Недопустимый формат {key}"));
            }
            *slot = Some(SecretString(value.into()));
        }
        if username.is_some() != password.is_some() {
            return Err("SOCKS5_USERNAME и SOCKS5_PASSWORD задаются вместе".into());
        }
        Ok(Self {
            telegram_bot_token: token.ok_or("Отсутствует TELEGRAM_BOT_TOKEN")?,
            proxy_credentials: username
                .zip(password)
                .map(|(username, password)| ProxyCredentials { username, password }),
        })
    }
}

fn valid_token(value: &str) -> bool {
    value.split_once(':').is_some_and(|(id, secret)| {
        !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_digit())
            && !secret.is_empty()
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })
}

fn valid_credential(value: &str) -> bool {
    (1..=255).contains(&value.len()) && !value.chars().any(char::is_control)
}
