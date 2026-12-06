/// Supported CLI locales.
///
/// Currently only `ZhCn` (`zh_cn`) and default `En` are implemented.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Locale {
    En,
    ZhCn,
}

impl Locale {
    /// Detect the active locale from `LC_ALL`, `LC_MESSAGES`, and `LANG` in POSIX precedence order.
    pub fn detect() -> Self {
        Self::from_env(|key| std::env::var(key).ok())
    }

    /// Detect the active locale using a custom environment lookup function.
    pub fn from_env<F>(get_var: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Some(val) = get_var(key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Self::parse(trimmed);
                }
            }
        }
        Locale::En
    }

    /// Parse a locale string such as `zh_CN.UTF-8`, `zh-CN`, or `en_US.UTF-8`.
    pub fn parse(raw: &str) -> Self {
        let base = raw
            .trim()
            .split(['.', '@'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .replace('-', "_");
        if base == "zh_cn" {
            Locale::ZhCn
        } else {
            Locale::En
        }
    }

    /// Return `zh_cn` when `self` is [`Locale::ZhCn`], otherwise `en`.
    pub fn text(self, en: &'static str, zh_cn: &'static str) -> &'static str {
        match self {
            Locale::En => en,
            Locale::ZhCn => zh_cn,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn parse_recognizes_zh_cn_variants() {
        for sample in ["zh_CN", "zh_cn", "zh_CN.UTF-8", "zh_CN.utf8", "zh-CN", "zh-cn@hans"] {
            assert_eq!(Locale::parse(sample), Locale::ZhCn, "failed for {sample}");
        }
    }

    #[test]
    fn parse_falls_back_to_en_for_other_locales() {
        for sample in ["", "C", "POSIX", "en_US.UTF-8", "zh_TW.UTF-8", "zh_HK", "ja_JP.UTF-8"] {
            assert_eq!(Locale::parse(sample), Locale::En, "failed for {sample}");
        }
    }

    #[test]
    fn from_env_respects_posix_precedence() {
        let env = HashMap::from([
            ("LC_ALL", "C"),
            ("LC_MESSAGES", "zh_CN.UTF-8"),
            ("LANG", "zh_CN.UTF-8"),
        ]);
        assert_eq!(
            Locale::from_env(|k| env.get(k).map(|v| (*v).to_string())),
            Locale::En
        );

        let env = HashMap::from([
            ("LC_ALL", ""),
            ("LC_MESSAGES", "zh_CN.UTF-8"),
            ("LANG", "en_US.UTF-8"),
        ]);
        assert_eq!(
            Locale::from_env(|k| env.get(k).map(|v| (*v).to_string())),
            Locale::ZhCn
        );

        let env = HashMap::from([("LANG", "zh_CN.UTF-8")]);
        assert_eq!(
            Locale::from_env(|k| env.get(k).map(|v| (*v).to_string())),
            Locale::ZhCn
        );
    }
}
