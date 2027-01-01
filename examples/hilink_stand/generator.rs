use serde::{Deserialize, Serialize};

pub const MAX_GENERATE_COUNT: usize = 50;

const ALPHANUMERIC_CHARS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789";
const UPPER_CHARS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
const LOWER_CHARS: &[u8] = b"abcdefghijkmnpqrstuvwxyz";
const DIGIT_CHARS: &[u8] = b"0123456789";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Digits4,
    Digits5,
    Digits6,
    Digits7,
    Digits8,
    Digits,
    Google,
    Hyphen,
    Alphanumeric,
    Multi,
    Repeat,
    Negative,
    All,
    Mixed,
}

const CORE_FORMATS: &[Format] = &[
    Format::Digits4,
    Format::Digits5,
    Format::Digits6,
    Format::Digits7,
    Format::Digits8,
    Format::Google,
    Format::Hyphen,
    Format::Alphanumeric,
    Format::Multi,
    Format::Repeat,
    Format::Negative,
];

impl Format {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "digits4" => Ok(Self::Digits4),
            "digits5" => Ok(Self::Digits5),
            "digits6" => Ok(Self::Digits6),
            "digits7" => Ok(Self::Digits7),
            "digits8" => Ok(Self::Digits8),
            "digits" => Ok(Self::Digits),
            "google" => Ok(Self::Google),
            "hyphen" | "3-3" => Ok(Self::Hyphen),
            "alphanumeric" | "alnum" => Ok(Self::Alphanumeric),
            "multi" => Ok(Self::Multi),
            "repeat" => Ok(Self::Repeat),
            "negative" => Ok(Self::Negative),
            "all" => Ok(Self::All),
            "mixed" => Ok(Self::Mixed),
            _ => Err(
                "Неизвестный формат. Допустимы: digits4, digits5, digits6, digits7, digits8, digits, google, hyphen, alphanumeric, multi, repeat, negative, all, mixed"
                    .into(),
            ),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Digits4 => "digits4",
            Self::Digits5 => "digits5",
            Self::Digits6 => "digits6",
            Self::Digits7 => "digits7",
            Self::Digits8 => "digits8",
            Self::Digits => "digits",
            Self::Google => "google",
            Self::Hyphen => "hyphen",
            Self::Alphanumeric => "alphanumeric",
            Self::Multi => "multi",
            Self::Repeat => "repeat",
            Self::Negative => "negative",
            Self::All => "all",
            Self::Mixed => "mixed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GeneratedSms {
    pub format: String,
    pub sender: String,
    pub content: String,
}

/// Простой детерминированный PRNG без внешних зависимостей и связи с правилами экстрактора.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() % upper as u64) as usize
    }

    fn digits(&mut self, len: usize, force_leading_zero: bool) -> String {
        let mut out = String::with_capacity(len);
        for i in 0..len {
            let d = if i == 0 && force_leading_zero {
                b'0'
            } else {
                DIGIT_CHARS[self.range(DIGIT_CHARS.len())]
            };
            out.push(char::from(d));
        }
        out
    }

    fn alphanumeric(&mut self, len: usize) -> String {
        let mut chars = Vec::with_capacity(len);
        // Гарантируем смесь верхнего/нижнего регистра и цифр при длине >= 4.
        chars.push(char::from(UPPER_CHARS[self.range(UPPER_CHARS.len())]));
        chars.push(char::from(LOWER_CHARS[self.range(LOWER_CHARS.len())]));
        chars.push(char::from(DIGIT_CHARS[self.range(DIGIT_CHARS.len())]));
        while chars.len() < len {
            chars.push(char::from(
                ALPHANUMERIC_CHARS[self.range(ALPHANUMERIC_CHARS.len())],
            ));
        }
        for i in (1..chars.len()).rev() {
            let j = self.range(i + 1);
            chars.swap(i, j);
        }
        chars.into_iter().collect()
    }
}

pub fn generate(
    format: Format,
    count: Option<usize>,
    seed: u64,
) -> Result<Vec<GeneratedSms>, String> {
    let default_count = match format {
        Format::All => CORE_FORMATS.len(),
        _ => 1,
    };
    let count = count.unwrap_or(default_count);
    if count == 0 || count > MAX_GENERATE_COUNT {
        return Err(format!(
            "Параметр --count должен быть в диапазоне 1..={MAX_GENERATE_COUNT}"
        ));
    }

    let mut rng = SplitMix64(seed);
    let mut items = Vec::with_capacity(count);
    for idx in 0..count {
        let concrete = match format {
            Format::All => CORE_FORMATS[idx % CORE_FORMATS.len()],
            Format::Mixed => CORE_FORMATS[rng.range(CORE_FORMATS.len())],
            other => other,
        };
        items.push(generate_one(concrete, &mut rng));
    }
    Ok(items)
}

fn generate_one(format: Format, rng: &mut SplitMix64) -> GeneratedSms {
    let leading_zero = rng.range(2) == 0;
    match format {
        Format::Digits4 | Format::Digits5 | Format::Digits6 | Format::Digits7 | Format::Digits8 => {
            let len = match format {
                Format::Digits4 => 4,
                Format::Digits5 => 5,
                Format::Digits6 => 6,
                Format::Digits7 => 7,
                Format::Digits8 => 8,
                _ => unreachable!(),
            };
            let code = rng.digits(len, leading_zero);
            let content = match rng.range(3) {
                0 => format!("Ваш код подтверждения: {code}"),
                1 => format!("Verification code: {code}. Do not share it."),
                _ => format!("{code} — код входа"),
            };
            GeneratedSms {
                format: format.as_str().into(),
                sender: "ExampleAuth".into(),
                content,
            }
        }
        Format::Digits => {
            let len = 4 + rng.range(5);
            let code = rng.digits(len, true);
            GeneratedSms {
                format: format.as_str().into(),
                sender: "ExampleAuth".into(),
                content: format!("Код для входа: {code}"),
            }
        }
        Format::Google => {
            let code = rng.digits(6, leading_zero);
            GeneratedSms {
                format: format.as_str().into(),
                sender: "Google".into(),
                content: format!("G-{code} is your Google verification code."),
            }
        }
        Format::Hyphen => {
            let left = rng.digits(3, leading_zero);
            let right = rng.digits(3, false);
            GeneratedSms {
                format: format.as_str().into(),
                sender: "ExampleCloud".into(),
                content: format!("Your login code is {left}-{right}"),
            }
        }
        Format::Alphanumeric => {
            let len = 4 + rng.range(7);
            let code = rng.alphanumeric(len);
            GeneratedSms {
                format: format.as_str().into(),
                sender: "ExampleID".into(),
                content: format!("Одноразовый код OTP: {code}"),
            }
        }
        Format::Multi => {
            let first = rng.digits(4, true);
            let second = rng.digits(6, leading_zero);
            let third = rng.alphanumeric(6);
            let content =
                format!("Код 1: {first}. Второй OTP: {second}. Код подтверждения: {third}.");
            GeneratedSms {
                format: format.as_str().into(),
                sender: "ExampleBank".into(),
                content,
            }
        }
        Format::Repeat => {
            let code = rng.digits(6, true);
            let content = format!("Код подтверждения: {code}. Повторяем ваш код: {code}.");
            GeneratedSms {
                format: format.as_str().into(),
                sender: "ExampleBank".into(),
                content,
            }
        }
        Format::Negative => {
            let amount = 1000 + rng.range(9000);
            let order = 100_000 + rng.range(899_999);
            let card = rng.digits(4, false);
            let day = 1 + rng.range(28);
            let month = 1 + rng.range(12);
            let phone = rng.digits(4, false);
            let content = format!(
                "Оплата {amount} ₽ по карте *{card} за заказ №{order}. Дата {day:02}.{month:02}.2026 14:30. Поддержка: +7 (900) 000-{phone} https://example.invalid/order/{order}"
            );
            GeneratedSms {
                format: format.as_str().into(),
                sender: "ExampleShop".into(),
                content,
            }
        }
        Format::All | Format::Mixed => unreachable!("concrete format required"),
    }
}
