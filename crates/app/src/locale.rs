//! 新装时的界面语言：跟随系统首选语言，中文（任何地区）用简体中文，其余用英文。
//! 桌面程序与 swoop-cli 共用这里的系统语言判断和 SWOOP_LANG 解析。

use swoop_i18n::Language;

/// `--lang` 与 SWOOP_LANG 的取值：保存用的语言名及其简写，不区分大小写
pub fn parse(value: &str) -> Option<Language> {
    match value.to_ascii_lowercase().as_str() {
        "zh-cn" | "zh" => Some(Language::Chinese),
        "en-us" | "en" => Some(Language::English),
        _ => None,
    }
}

/// 由语言标签（`zh-Hans-CN`、`zh_TW.UTF-8`、`en-US` 等）决定界面语言
fn language_for(tag: &str) -> Language {
    let primary = tag.split(['-', '_', '.', '@']).next().unwrap_or_default();
    if primary.eq_ignore_ascii_case("zh") { Language::Chinese } else { Language::English }
}

/// 系统界面的首选语言标签；读不到时为 None
#[cfg(windows)]
fn system_tag() -> Option<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
        fn LCIDToLocaleName(locale: u32, name: *mut u16, len: i32, flags: u32) -> i32;
    }
    // LOCALE_NAME_MAX_LENGTH
    let mut name = [0u16; 85];
    // SAFETY: 缓冲区长度如实传入；返回值是写入的字符数（含结尾 0），失败为 0
    let len =
        unsafe { LCIDToLocaleName(u32::from(GetUserDefaultUILanguage()), name.as_mut_ptr(), name.len() as i32, 0) };
    let len = usize::try_from(len).ok().filter(|len| *len > 1)?;
    String::from_utf16(&name[..len - 1]).ok()
}

#[cfg(target_os = "macos")]
fn system_tag() -> Option<String> {
    objc2_foundation::NSLocale::preferredLanguages().firstObject().map(|tag| tag.to_string())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn system_tag() -> Option<String> {
    let tag = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|v| !v.is_empty()))?;
    // C / POSIX 区域说明不了用户的语言，按读不到处理
    let base = tag.split(['.', '@']).next().unwrap_or_default();
    (!base.eq_ignore_ascii_case("c") && !base.eq_ignore_ascii_case("posix")).then_some(tag)
}

/// 系统首选语言对应的界面语言；读不到系统设置时用默认的简体中文
pub fn system_language() -> Language {
    system_tag().map_or_else(Language::default, |tag| language_for(&tag))
}

/// SWOOP_LANG 指定的界面语言：只影响本次运行，不写回设置
pub fn env_language() -> Option<Language> {
    std::env::var("SWOOP_LANG").ok().and_then(|value| parse(&value))
}

/// 不读设置时的界面语言：SWOOP_LANG，其次系统语言
pub fn preferred_language() -> Language {
    env_language().unwrap_or_else(system_language)
}

/// 设置里保存的界面语言；没有保存或无法识别时用默认
pub fn saved_language(store: &swoop_core::Store) -> Language {
    store.get_setting("language").ok().flatten().and_then(|value| Language::parse(&value)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chinese_in_any_region_or_script_uses_chinese() {
        for tag in ["zh-CN", "zh-Hans-CN", "zh-Hant-TW", "zh_TW.UTF-8", "ZH"] {
            assert_eq!(language_for(tag), Language::Chinese, "{tag}");
        }
        for tag in ["en-US", "en_GB.UTF-8", "ja-JP", "fr", "C", "zu-ZA"] {
            assert_eq!(language_for(tag), Language::English, "{tag}");
        }
    }

    #[test]
    fn lang_values_accept_stored_names_and_short_forms() {
        for (value, language) in [
            ("zh-CN", Language::Chinese),
            ("zh", Language::Chinese),
            ("en-US", Language::English),
            ("EN", Language::English),
        ] {
            assert_eq!(parse(value), Some(language), "{value}");
        }
        for value in ["fr-FR", "zh-TW", ""] {
            assert_eq!(parse(value), None, "{value}");
        }
    }

    #[test]
    fn saved_language_comes_from_the_settings_table() {
        let store = swoop_core::Store::in_memory().unwrap();
        assert_eq!(saved_language(&store), Language::Chinese, "没有保存时用默认");
        store.set_setting("language", "en-US").unwrap();
        assert_eq!(saved_language(&store), Language::English);
        store.set_setting("language", "fr-FR").unwrap();
        assert_eq!(saved_language(&store), Language::Chinese, "无法识别时用默认");
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn reads_the_system_language_tag() {
        let tag = system_tag().expect("系统语言");
        assert!(tag.len() >= 2 && tag.is_ascii(), "{tag}");
    }
}
