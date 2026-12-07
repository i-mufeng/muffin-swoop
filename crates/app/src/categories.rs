//! 可配置分类。规则按顺序匹配；已存在的下载文件不随规则变动而移动。
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use swoop_core::Store;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryRule {
    pub name: String,
    pub extensions: String,
    pub domains: String,
    pub directory: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Categories {
    pub enabled: bool,
    pub rules: Vec<CategoryRule>,
}

impl Default for Categories {
    fn default() -> Self {
        Self {
            enabled: false,
            rules: [
                (swoop_i18n::tr!("压缩包"), "zip rar 7z tar.gz tar.xz gz bz2", "Archives"),
                (swoop_i18n::tr!("程序"), "exe msi dmg pkg appimage", "Applications"),
                (swoop_i18n::tr!("文档"), "pdf doc docx xls xlsx ppt pptx txt epub", "Documents"),
                (swoop_i18n::tr!("视频"), "mp4 mkv mov avi webm m3u8 mpd", "Video"),
                (swoop_i18n::tr!("音乐"), "mp3 flac wav aac m4a ogg", "Music"),
                (swoop_i18n::tr!("图片"), "jpg jpeg png gif webp svg heic avif", "Pictures"),
            ]
            .into_iter()
            .map(|(name, extensions, directory)| CategoryRule {
                name: name.into(),
                extensions: extensions.into(),
                domains: String::new(),
                directory: directory.into(),
            })
            .collect(),
        }
    }
}

fn tokens(value: &str) -> impl Iterator<Item = &str> {
    value.split(|c: char| c.is_whitespace() || c == ',' || c == ';').filter(|s| !s.is_empty())
}

impl CategoryRule {
    pub fn validate(&self) -> Result<(), String> {
        self.validate_stored()?;
        // 只接受子目录或完整路径：Windows 上 `D:x`、`\x` 会相对于某个盘的当前目录解析，`:`、`"` 不能出现在文件名里
        let trimmed = self.directory.trim();
        let directory = Path::new(trimmed);
        let prefix = match directory.components().next() {
            Some(Component::Prefix(prefix)) => prefix.as_os_str().len(),
            _ => 0,
        };
        if (!directory.is_absolute() && (prefix > 0 || directory.has_root()))
            || (cfg!(windows) && trimmed[prefix..].contains([':', '"']))
        {
            return Err(swoop_i18n::tr!("保存目录需要填写子目录或完整路径").into());
        }
        Ok(())
    }

    /// 读取已保存规则时的检查，不含后来才加的目录写法限制：早先保存的 `\Media`、`D:Video`
    /// 照原样读出并继续生效，编辑后再次保存时才要求改成子目录或完整路径。
    fn validate_stored(&self) -> Result<(), String> {
        if self.name.trim().is_empty() || self.name.chars().count() > 40 {
            return Err(swoop_i18n::tr!("分类名称需要 1–40 个字符").into());
        }
        if self.extensions.len() > 2048 || self.domains.len() > 2048 || self.directory.len() > 4096 {
            return Err(swoop_i18n::tr!("分类规则过长").into());
        }
        if tokens(&self.extensions).next().is_none() && tokens(&self.domains).next().is_none() {
            return Err(swoop_i18n::tr!("请填写扩展名或域名").into());
        }
        for ext in tokens(&self.extensions) {
            if ext.trim_start_matches('.').is_empty()
                || !ext.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
            {
                return Err(swoop_i18n::trf!("扩展名无效：{ext}"));
            }
        }
        for domain in tokens(&self.domains) {
            canonical_domain(domain)?;
        }
        let directory = Path::new(self.directory.trim());
        if self.directory.trim().is_empty()
            || self.directory.chars().any(char::is_control)
            || directory.components().any(|c| matches!(c, Component::ParentDir))
            || self.directory.contains(['<', '>', '|', '?', '*'])
        {
            return Err(swoop_i18n::tr!("保存目录无效，不能含 .. 或通配符").into());
        }
        Ok(())
    }

    fn matches(&self, url: &url::Url, file_name: &str) -> bool {
        let extensions: Vec<_> = tokens(&self.extensions).collect();
        let domains: Vec<_> = tokens(&self.domains).collect();
        let name = file_name.to_lowercase();
        let matches_ext = extensions.is_empty()
            || extensions
                .iter()
                .any(|ext| name.ends_with(&format!(".{}", ext.trim_start_matches('.').to_ascii_lowercase())));
        let host = url.host_str().unwrap_or("");
        let matches_domain = domains.is_empty()
            || domains.iter().any(|domain| {
                canonical_domain(domain).is_ok_and(|(pattern, subdomains)| {
                    host == pattern || (subdomains && host.ends_with(&format!(".{pattern}")))
                })
            });
        matches_ext && matches_domain
    }
}

fn canonical_domain(input: &str) -> Result<(String, bool), String> {
    let subdomains = input.starts_with("*.");
    let domain = input.strip_prefix("*.").unwrap_or(input);
    if domain.is_empty() || domain.contains(['/', '\\', ':', '?', '#', '@', '*']) {
        return Err(swoop_i18n::trf!("域名无效：{input}"));
    }
    let parsed = url::Url::parse(&format!("https://{domain}")).map_err(|_| swoop_i18n::trf!("域名无效：{input}"))?;
    Ok((parsed.host_str().ok_or(swoop_i18n::tr!("域名无效"))?.to_string(), subdomains))
}

impl Categories {
    pub fn validate(&self) -> Result<(), String> {
        self.validate_rules(CategoryRule::validate)
    }
    fn validate_rules(&self, check: impl Fn(&CategoryRule) -> Result<(), String>) -> Result<(), String> {
        if self.rules.len() > 100 {
            return Err(swoop_i18n::tr!("最多支持 100 个分类").into());
        }
        let mut names = std::collections::HashSet::new();
        for rule in &self.rules {
            check(rule)?;
            if !names.insert(rule.name.trim().to_lowercase()) {
                return Err(swoop_i18n::tr!("分类名称不能重复").into());
            }
        }
        Ok(())
    }
    pub fn load(store: &Store) -> Self {
        store
            .get_setting("categories")
            .ok()
            .flatten()
            .and_then(|json| serde_json::from_str::<Self>(&json).ok())
            .filter(|value| value.validate_rules(CategoryRule::validate_stored).is_ok())
            .unwrap_or_default()
    }
    pub fn save(&self, store: &Store) -> Result<(), String> {
        self.validate()?;
        let json = serde_json::to_string(self).map_err(|e| e.to_string())?;
        store.set_setting("categories", &json).map_err(|e| e.to_string())
    }
    /// 新安装：开启分类并在下载目录下预建各分类目录。建目录失败只记日志，下载时仍会按需创建。
    pub fn init_fresh(store: &Store, base: &Path) -> Self {
        let categories = Self { enabled: true, ..Default::default() };
        if let Err(error) = categories.save(store) {
            tracing::warn!("分类设置未保存：{error}");
        }
        categories.create_dirs(base);
        categories
    }
    pub fn create_dirs(&self, base: &Path) {
        for rule in &self.rules {
            let dir = base.join(rule.directory.trim());
            if let Err(error) = std::fs::create_dir_all(&dir) {
                tracing::warn!(path = %dir.display(), "创建分类目录失败：{error}");
            }
        }
    }
    pub fn classify(&self, raw: &str, file_name: Option<&str>) -> Option<&CategoryRule> {
        let url = url::Url::parse(raw).ok()?;
        let decoded = percent_encoding::percent_decode_str(url.path()).decode_utf8_lossy();
        let name = file_name.unwrap_or_else(|| decoded.rsplit('/').next().unwrap_or(""));
        self.rules.iter().find(|rule| rule.matches(&url, name))
    }
    pub fn target(&self, base: &Path, url: &str, file_name: Option<&str>) -> PathBuf {
        if !self.enabled {
            return base.into();
        }
        self.classify(url, file_name).map(|rule| base.join(rule.directory.trim())).unwrap_or_else(|| base.into())
    }
    /// 新任务的保存目录和交给引擎的 `route_base`。启用分类且文件名还没定时，目录只是按链接暂定的：
    /// 引擎探测到真实文件名后在 `base` 下重新归类一次（见 [`router`]）。
    pub fn placement(&self, base: &Path, url: &str, file_name: Option<&str>) -> (PathBuf, Option<PathBuf>) {
        let route_base = (self.enabled && file_name.is_none()).then(|| base.to_path_buf());
        (self.target(base, url, file_name), route_base)
    }
}

/// 引擎探测完成后按响应归类。文件名取自 Content-Disposition，缺扩展名时引擎已按 Content-Type 补上。
/// 每次读取已保存的规则，规则改动对还没开始的任务同样生效；分类关闭时不改目录。
pub fn router(store: Arc<Store>) -> swoop_core::DestinationRouter {
    Arc::new(move |input| {
        let categories = Categories::load(&store);
        categories.enabled.then(|| categories.target(input.base, input.url.as_str(), Some(input.file_name)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routes_by_type_domain_and_priority_without_prefix_host_confusion() {
        let mut rules = Categories { enabled: true, ..Default::default() };
        rules.rules.insert(
            0,
            CategoryRule {
                name: "工作".into(),
                extensions: "zip".into(),
                domains: "*.example.com".into(),
                directory: "Work".into(),
            },
        );
        assert_eq!(
            rules.target(Path::new("downloads"), "https://cdn.example.com/a.ZIP?x=.mp4", None),
            PathBuf::from("downloads/Work")
        );
        assert_eq!(
            rules.target(Path::new("downloads"), "https://badexample.com/a.zip", None),
            PathBuf::from("downloads/Archives")
        );
        assert_eq!(
            rules.target(Path::new("downloads"), "https://a.test/get", Some("real.mp4")),
            PathBuf::from("downloads/Video")
        );
        assert_eq!(
            rules.target(Path::new("downloads"), "https://a.test/a%2Ezip", None),
            PathBuf::from("downloads/Archives")
        );
        rules.enabled = false;
        assert_eq!(rules.target(Path::new("downloads"), "https://a.test/a.zip", None), PathBuf::from("downloads"));
    }
    #[test]
    fn unnamed_links_are_placed_provisionally_and_routed_by_the_probed_name() {
        let base = Path::new("downloads");
        let url = url::Url::parse("https://a.test/dl.php?id=1").unwrap();
        let store = Arc::new(Store::in_memory().unwrap());
        let route = |file_name: &str| {
            router(store.clone())(&swoop_core::RouteInput { url: &url, file_name, content_type: None, base })
        };
        let mut rules = Categories::default();
        assert_eq!(rules.placement(base, url.as_str(), None), (base.to_path_buf(), None), "分类关闭时不交给引擎归类");
        assert_eq!(route("dl.pdf"), None);

        rules.enabled = true;
        rules.save(&store).unwrap();
        assert_eq!(rules.placement(base, url.as_str(), None), (base.to_path_buf(), Some(base.to_path_buf())));
        assert_eq!(route("dl.pdf"), Some(base.join("Documents")));
        assert_eq!(route("dl.php"), Some(base.to_path_buf()), "没有规则匹配就回到基础目录");
        // 名字已定的任务直接按名字归类
        assert_eq!(rules.placement(base, url.as_str(), Some("clip.mp4")), (base.join("Video"), None));

        rules.rules.retain(|rule| rule.directory != "Documents");
        rules.save(&store).unwrap();
        assert_eq!(route("dl.pdf"), Some(base.to_path_buf()), "保存后的规则对未开始的任务生效");
    }
    #[test]
    fn save_directory_is_a_subfolder_or_a_full_path() {
        let rule = |directory: &str| CategoryRule {
            name: "视频".into(),
            extensions: "mp4".into(),
            domains: String::new(),
            directory: directory.into(),
        };
        assert!(rule("Video").validate().is_ok());
        assert!(rule("Video/HD").validate().is_ok());
        let absolute = std::env::temp_dir().join("Video");
        assert!(rule(&absolute.display().to_string()).validate().is_ok());
        #[cfg(windows)]
        {
            for bad in [r"D:Video", r"\Video", "视频: HD", r#"say "hi""#, r"Video\a:b"] {
                assert!(rule(bad).validate().is_err(), "{bad:?}");
            }
            assert!(rule(r"\\nas\share\Video").validate().is_ok());
        }
    }
    #[test]
    fn rules_survive_reopen_and_bad_rules_fail_before_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.db");
        let store = Store::open(&path).unwrap();
        let mut rules = Categories { enabled: true, ..Default::default() };
        rules.save(&store).unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(Categories::load(&store), rules);
        rules.rules[0].directory = "../escape".into();
        assert!(rules.save(&store).is_err());
        assert_ne!(Categories::load(&store), rules);
        rules.rules[0].directory = "safe".into();
        rules.rules[0].domains = "good.test@bad.test".into();
        assert!(rules.validate().is_err());
    }
    #[cfg(windows)]
    #[test]
    fn rules_saved_before_the_directory_check_still_load_and_route() {
        let store = Store::in_memory().unwrap();
        let mut rules = Categories { enabled: true, ..Default::default() };
        rules.rules[3].directory = r"\Downloads\Video".into();
        rules.rules[4].directory = "D:Music".into();
        store.set_setting("categories", &serde_json::to_string(&rules).unwrap()).unwrap();

        let loaded = Categories::load(&store);
        assert_eq!(loaded, rules, "旧写法的目录不能让整份配置回到默认值");
        assert_eq!(
            loaded.target(Path::new(r"C:\base"), "https://a.test/clip.mp4", None),
            PathBuf::from(r"C:\Downloads\Video")
        );
        assert!(loaded.save(&store).is_err(), "再次保存前要求改成子目录或完整路径");
        assert_eq!(Categories::load(&store), rules, "保存被拒绝时原配置还在");
    }
    #[test]
    fn fresh_install_enables_categories_and_creates_folders() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::in_memory().unwrap();
        let base = dir.path().join("Downloads");
        let categories = Categories::init_fresh(&store, &base);
        assert!(categories.enabled);
        assert_eq!(Categories::load(&store), categories);
        for rule in &categories.rules {
            assert!(base.join(&rule.directory).is_dir(), "{}", rule.directory);
        }
        // 已有安装没有保存过分类时仍是关闭状态
        assert!(!Categories::load(&Store::in_memory().unwrap()).enabled);
    }
}
