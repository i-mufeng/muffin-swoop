//! Command-line parsing is shared by the GUI binary and the Windows console binary.
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use swoop_i18n::Language;

use crate::browsers;
use crate::instance::{self, Command, ConflictAction, RequestHeaders};

/// Recognised only before the subcommand; afterwards every token belongs to the subcommand,
/// so an option value that happens to read `--json` is never swallowed.
const GLOBAL_OPTIONS: [&str; 3] = ["--data-dir", "--json", "--lang"];
const MAX_HEADER_FILE: u64 = 64 * 1024;

/// Command syntax and JSON keys are the same in every language; only descriptions are translated.
fn help() -> String {
    use swoop_i18n::tr;
    let options = [
        ("--data-dir PATH", tr!("使用该数据目录的实例；默认读取 SWOOP_DATA_DIR")),
        ("--json", tr!("帮助、版本和 browsers list 也输出 JSON")),
        ("--lang zh-CN|en-US", tr!("提示语言；默认取 SWOOP_LANG，其次系统语言")),
        ("--help, -h", tr!("显示帮助")),
        ("--version, -V", tr!("显示版本")),
    ];
    let commands = [
        ("status", tr!("输出任务与队列 JSON（不含 URL 和请求头）")),
        ("show", tr!("显示已有桌面窗口")),
        ("exit", tr!("让桌面应用正常退出，等同托盘菜单的退出；也可写作 quit")),
        ("resolve ID --action overwrite|rename|skip", tr!("处理单个同名冲突")),
        ("conflict-policy [ask|rename|overwrite|skip]", tr!("查询或保存同名文件默认策略")),
        ("add URL [--dir PATH] [--name NAME] [--queue ID]", tr!("将 HTTP(S)/FTP(S) 链接加入已有实例")),
        ("    [--header 'Name: Value']... [--header-file FILE]", tr!("附加 HTTP 请求头，可重复；文件中每行一个")),
        ("    [--cookie STRING] [--referer URL] [--user-agent STRING]", tr!("对应 Cookie、Referer、User-Agent 请求头")),
        ("pause ID", tr!("暂停任务")),
        ("resume ID", tr!("继续任务")),
        ("queue-start ID", tr!("启动队列")),
        ("queue-stop ID", tr!("停止队列及其在途任务")),
        (
            "media-add URL --output FILE [--duration SEC] [--max-height N] [--audio-language TAG] [--speed-limit BPS]",
            tr!("创建媒体下载（HLS/DASH/MMS），输出 .mp4 或 .mkv"),
        ),
        ("media-status [ID]", tr!("查询媒体任务（不含源链接/请求头）")),
        ("media-stop ID", tr!("停止媒体任务")),
        ("media-limit ID BPS", tr!("设置媒体任务限速，0 不限速")),
        ("media-retry ID", tr!("继续已停止/失败媒体任务")),
        ("media-resolve ID --action overwrite|rename|skip", tr!("处理媒体同名冲突")),
        (
            "grabber-create URL --dir PATH [--depth N] [--pages N] [--bytes N] [--concurrency N]",
            tr!("创建项目（不开始抓取）"),
        ),
        ("grabber-open PATH", tr!("打开已有项目")),
        ("grabber-run", tr!("运行当前项目")),
        ("grabber-stop", tr!("停止当前抓取")),
        ("grabber-status", tr!("查询当前项目及最近异步操作")),
        ("browsers list", tr!("扫描已安装的浏览器并输出扩展状态")),
        (
            "browsers install --all|--id ID [--silent] [--ext-dir PATH]",
            tr!("把扩展登记到识别到的浏览器；--silent 时跳过引导类策略"),
        ),
        ("browsers uninstall", tr!("移除已登记的扩展（注册表 / policies.json）")),
        ("browsers guide --id ID", tr!("打开扩展页并定位安装包，引导拖拽安装")),
    ];
    let mut out = format!(
        "{}\n\n{}\n  swoop-cli [--data-dir PATH] [--json] [--lang zh-CN|en-US] COMMAND\n",
        tr!("Swoop 命令行"),
        tr!("用法："),
    );
    for (heading, rows) in [(tr!("全局选项："), &options[..]), (tr!("命令："), &commands[..])] {
        out.push_str(&format!("\n{heading}\n"));
        for (syntax, description) in rows {
            if syntax.len() <= 22 {
                out.push_str(&format!("  {syntax:<24}{description}\n"));
            } else {
                out.push_str(&format!("  {syntax}\n  {:<24}{description}\n", ""));
            }
        }
    }
    out.push_str(&format!(
        "\n{}\n{}\n",
        tr!("全局选项写在命令之前。控制命令均输出 JSON；没有运行中的实例时返回非零，不启动 GUI、不写数据库。"),
        tr!("Windows 脚本请使用 swoop-cli.exe；swoop.exe 是没有控制台的桌面程序。"),
    ));
    out
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Help(bool),
    Version(bool),
    Browsers { json: bool, action: browsers::Action },
    Request { data: PathBuf, command: Command },
}

/// `--lang` and SWOOP_LANG: the stored language names and their short forms.
fn parse_language(value: &str) -> Option<Language> {
    match value.to_ascii_lowercase().as_str() {
        "zh-cn" | "zh" => Some(Language::Chinese),
        "en-us" | "en" => Some(Language::English),
        _ => None,
    }
}

/// The command line never opens the database, so the desktop's language setting is out of
/// reach: SWOOP_LANG decides, then the operating system's display language.
pub fn preferred_language() -> Language {
    std::env::var("SWOOP_LANG").ok().and_then(|value| parse_language(&value)).unwrap_or_else(system_language)
}

#[cfg(windows)]
fn system_language() -> Language {
    // Primary language identifier of the user's display language; LANG_CHINESE is 0x04.
    if unsafe { GetUserDefaultUILanguage() } & 0x3ff == 0x04 { Language::Chinese } else { Language::English }
}

#[cfg(not(windows))]
fn system_language() -> Language {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()));
    match locale.as_deref().map(|locale| locale.split(['.', '@']).next().unwrap_or_default().to_ascii_lowercase()) {
        // Unset or the "C" locale says nothing about the user: keep the application default.
        None => Language::default(),
        Some(locale) if matches!(locale.as_str(), "c" | "posix") => Language::default(),
        Some(locale) if locale.starts_with("zh") => Language::Chinese,
        Some(_) => Language::English,
    }
}

// Win32_Globalization is not among this crate's windows-sys features; both are kernel32 exports.
#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetUserDefaultUILanguage() -> u16;
    fn WideCharToMultiByte(
        code_page: u32,
        flags: u32,
        wide: *const u16,
        wide_length: i32,
        bytes: *mut u8,
        bytes_length: i32,
        default_char: *const u8,
        used_default_char: *mut i32,
    ) -> i32;
}

fn text(value: OsString) -> Result<String, String> {
    value.into_string().map_err(|_| swoop_i18n::tr!("命令与选项值必须是有效 Unicode").into())
}
fn id(value: OsString) -> Result<u64, String> {
    text(value)?.parse::<u64>().ok().filter(|id| *id > 0).ok_or_else(|| swoop_i18n::tr!("ID 必须是正整数").into())
}
fn absolute(path: PathBuf) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path)
    } else {
        std::env::current_dir().map(|cwd| cwd.join(path)).map_err(|_| swoop_i18n::tr!("无法读取当前目录").into())
    }
}
fn misplaced_global(argument: &OsStr) -> Option<String> {
    let option = argument.to_str().filter(|option| GLOBAL_OPTIONS.contains(option))?;
    Some(swoop_i18n::trf!("全局选项 {option} 必须写在命令之前"))
}
fn unknown_option(option: &str) -> String {
    misplaced_global(OsStr::new(option)).unwrap_or_else(|| swoop_i18n::trf!("未知或重复选项：{option}"))
}
/// Every subcommand ends here: anything left over is an error, never ignored.
fn finish(mut rest: impl Iterator<Item = OsString>) -> Result<(), String> {
    match rest.next() {
        None => Ok(()),
        Some(extra) => Err(misplaced_global(&extra).unwrap_or_else(|| swoop_i18n::tr!("命令包含多余参数").into())),
    }
}

/// `Name: Value`. A malformed line may be a pasted secret, so errors never repeat the input.
fn header_line(line: &str) -> Option<(String, String)> {
    let (name, value) = line.split_once(':')?;
    let (name, value) = (name.trim(), value.trim());
    (!name.is_empty() && !value.is_empty()).then(|| (name.to_owned(), value.to_owned()))
}

/// One header per line. Keeps cookies and tokens out of the process command line, which
/// other processes of the same user (and `ps` on Unix) can read.
fn header_file(path: &OsStr) -> Result<Vec<(String, String)>, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_HEADER_FILE + 1).read_to_end(&mut bytes))
        .map_err(|error| swoop_i18n::trf!("无法读取请求头文件：{error}"))?;
    if bytes.len() as u64 > MAX_HEADER_FILE {
        return Err(swoop_i18n::tr!("请求头文件不能超过 64 KiB").into());
    }
    let content = std::str::from_utf8(&bytes).map_err(|_| swoop_i18n::tr!("请求头文件必须是 UTF-8 文本"))?;
    let mut headers = Vec::new();
    for (index, line) in content.trim_start_matches('\u{feff}').lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let number = index + 1;
        headers
            .push(header_line(line).ok_or_else(|| swoop_i18n::trf!("请求头文件第 {number} 行需要 Name: Value 格式"))?);
    }
    Ok(headers)
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Invocation, String> {
    let mut rest = args.into_iter();
    let mut data = None;
    let mut json = false;
    let command = loop {
        let Some(arg) = rest.next() else {
            return Ok(Invocation::Help(json));
        };
        if arg == "--data-dir" {
            data = Some(
                rest.next()
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .ok_or(swoop_i18n::tr!("--data-dir 需要路径"))?,
            );
        } else if arg == "--json" {
            json = true;
        } else if arg == "--lang" {
            let value = text(rest.next().ok_or(swoop_i18n::tr!("--lang 需要 zh-CN 或 en-US"))?)?;
            // Applies at once so that every later message, errors included, uses it.
            swoop_i18n::set_language(parse_language(&value).ok_or(swoop_i18n::tr!("--lang 需要 zh-CN 或 en-US"))?);
        } else {
            break text(arg)?;
        }
    };
    let data = || absolute(data.unwrap_or_else(instance::data_dir));
    let command = match command.as_str() {
        "--help" | "-h" | "help" => {
            if let Some(extra) = rest.next() {
                return Err(
                    misplaced_global(&extra).unwrap_or_else(|| swoop_i18n::tr!("帮助命令不接受额外参数").into())
                );
            }
            return Ok(Invocation::Help(json));
        }
        "--version" | "-V" => {
            if let Some(extra) = rest.next() {
                return Err(
                    misplaced_global(&extra).unwrap_or_else(|| swoop_i18n::tr!("版本命令不接受额外参数").into())
                );
            }
            return Ok(Invocation::Version(json));
        }
        "status" => Command::Status,
        "show" => Command::Show,
        "exit" | "quit" => Command::Quit,
        "resolve" | "media-resolve" => {
            let id = id(rest.next().ok_or(swoop_i18n::tr!("需要任务 ID"))?)?;
            if rest.next().as_deref() != Some(std::ffi::OsStr::new("--action")) {
                return Err(swoop_i18n::tr!("resolve 需要 --action").into());
            }
            let action = ConflictAction::parse(&text(rest.next().ok_or(swoop_i18n::tr!("--action 需要策略"))?)?)?;
            let command = if command == "media-resolve" {
                Command::MediaResolve { id, action }
            } else {
                Command::Resolve { id, action }
            };
            command.validate()?;
            command
        }
        "conflict-policy" => Command::ConflictPolicy {
            policy: match rest.next() {
                None => None,
                Some(value) => match misplaced_global(&value) {
                    Some(error) => return Err(error),
                    None => Some(ConflictAction::parse(&text(value)?)?),
                },
            },
        },
        "pause" | "resume" | "queue-start" | "queue-stop" => {
            let id = id(rest.next().ok_or(swoop_i18n::tr!("命令需要 ID"))?)?;
            match command.as_str() {
                "pause" => Command::Pause { id },
                "resume" => Command::Resume { id },
                "queue-start" => Command::QueueStart { id },
                _ => Command::QueueStop { id },
            }
        }
        "media-add" | "media-status" | "media-stop" | "media-retry" | "media-limit" | "grabber-create"
        | "grabber-open" | "grabber-run" | "grabber-stop" | "grabber-status" => {
            let command = parse_desktop(&command, rest.collect())?;
            command.validate()?;
            return Ok(Invocation::Request { data: data()?, command });
        }
        "add" => {
            let url = text(rest.next().ok_or(swoop_i18n::tr!("add 需要 HTTP(S)/FTP(S) 链接"))?)?;
            instance::download_url(&url)?;
            let (mut directory, mut name, mut queue) = (None, None, None);
            let mut headers = RequestHeaders::default();
            while let Some(option) = rest.next() {
                let option = text(option)?;
                let known = [
                    "--dir",
                    "--name",
                    "--queue",
                    "--header",
                    "--header-file",
                    "--cookie",
                    "--referer",
                    "--user-agent",
                ];
                if !known.contains(&option.as_str()) {
                    return Err(unknown_option(&option));
                }
                let value = rest.next().ok_or_else(|| swoop_i18n::trf!("{option} 需要值"))?;
                match option.as_str() {
                    "--dir" if directory.is_none() => directory = Some(absolute(PathBuf::from(value))?),
                    "--name" if name.is_none() => name = Some(text(value)?),
                    "--queue" if queue.is_none() => queue = Some(id(value)?),
                    "--header" => {
                        let (name, value) =
                            header_line(&text(value)?).ok_or(swoop_i18n::tr!("--header 需要 Name: Value 格式"))?;
                        headers.push(name, value);
                    }
                    "--header-file" => {
                        for (name, value) in header_file(&value)? {
                            headers.push(name, value);
                        }
                    }
                    "--cookie" => headers.push("Cookie".into(), text(value)?),
                    "--referer" => headers.push("Referer".into(), text(value)?),
                    "--user-agent" => headers.push("User-Agent".into(), text(value)?),
                    _ => return Err(unknown_option(&option)),
                }
            }
            let command = Command::Add { url, directory, name, queue, headers };
            command.validate()?;
            return Ok(Invocation::Request { data: data()?, command });
        }
        "browsers" => {
            let sub =
                text(rest.next().ok_or(swoop_i18n::tr!("browsers 需要子命令：list / install / uninstall / guide"))?)?;
            let action = match sub.as_str() {
                "list" => {
                    finish(rest)?;
                    browsers::Action::List
                }
                "install" | "uninstall" | "guide" => {
                    let mut all = false;
                    let mut id = None;
                    let mut silent = false;
                    let mut ext_dir = None;
                    while let Some(option) = rest.next() {
                        let option = text(option)?;
                        let mut need = || -> Result<String, String> {
                            text(rest.next().ok_or_else(|| swoop_i18n::trf!("{option} 需要值"))?)
                        };
                        match option.as_str() {
                            "--all" => all = true,
                            "--id" if id.is_none() => id = Some(need()?),
                            "--silent" => silent = true,
                            "--ext-dir" if ext_dir.is_none() => ext_dir = Some(absolute(PathBuf::from(need()?))?),
                            _ => {
                                return Err(misplaced_global(OsStr::new(&option))
                                    .unwrap_or_else(|| swoop_i18n::trf!("未知选项：{option}")));
                            }
                        }
                    }
                    match sub.as_str() {
                        "install" => browsers::Action::Install { all, id, silent, ext_dir },
                        "uninstall" => browsers::Action::Uninstall { ext_dir },
                        _ => browsers::Action::Guide { id: id.ok_or(swoop_i18n::tr!("guide 需要 --id"))?, ext_dir },
                    }
                }
                _ => return Err(swoop_i18n::tr!("未知的 browsers 子命令（list / install / uninstall / guide）").into()),
            };
            return Ok(Invocation::Browsers { json, action });
        }
        _ => return Err(swoop_i18n::trf!("未知命令：{command}；使用 --help 查看帮助")),
    };
    finish(rest)?;
    Ok(Invocation::Request { data: data()?, command })
}

fn required_path(value: OsString) -> Result<PathBuf, String> {
    if value.is_empty() {
        return Err(swoop_i18n::tr!("路径不能为空").into());
    }
    absolute(PathBuf::from(value))
}

fn parse_desktop(command: &str, args: Vec<OsString>) -> Result<Command, String> {
    let mut args = args.into_iter();
    let result = match command {
        "media-status" => Command::MediaStatus {
            id: match args.next() {
                None => None,
                Some(value) => match misplaced_global(&value) {
                    Some(error) => return Err(error),
                    None => Some(id(value)?),
                },
            },
        },
        "media-limit" => Command::MediaLimit {
            id: id(args.next().ok_or(swoop_i18n::tr!("需要媒体任务 ID"))?)?,
            speed_limit_bps: number(args.next())?.ok_or(swoop_i18n::tr!("需要限速值，0 表示不限速"))?,
        },
        "media-stop" => Command::MediaStop { id: id(args.next().ok_or(swoop_i18n::tr!("需要媒体任务 ID"))?)? },
        "media-retry" => Command::MediaRetry { id: id(args.next().ok_or(swoop_i18n::tr!("需要媒体任务 ID"))?)? },
        "grabber-open" => Command::GrabberOpen {
            directory: required_path(args.next().ok_or(swoop_i18n::tr!("需要项目目录"))?)?,
        },
        "grabber-run" => Command::GrabberRun,
        "grabber-stop" => Command::GrabberStop,
        "grabber-status" => Command::GrabberStatus,
        "media-add" | "grabber-create" => {
            let url = text(args.next().ok_or(swoop_i18n::tr!("需要下载链接"))?)?;
            if command == "media-add" {
                instance::media_url(&url)?;
            } else {
                instance::network_url(&url)?;
            }
            let allowed: &[&str] = if command == "media-add" {
                &["--output", "--duration", "--max-height", "--audio-language", "--speed-limit"]
            } else {
                &["--dir", "--depth", "--pages", "--bytes", "--concurrency"]
            };
            let mut options = std::collections::BTreeMap::new();
            while let Some(option) = args.next() {
                let option = text(option)?;
                if !allowed.contains(&option.as_str()) || options.contains_key(&option) {
                    return Err(unknown_option(&option));
                }
                let value =
                    args.next().filter(|v| !v.is_empty()).ok_or_else(|| swoop_i18n::trf!("{option} 需要非空值"))?;
                options.insert(option, value);
            }
            if command == "media-add" {
                Command::MediaAdd {
                    url,
                    output: required_path(
                        options.remove("--output").ok_or(swoop_i18n::tr!("media-add 需要 --output"))?,
                    )?,
                    duration: number(options.remove("--duration"))?,
                    max_height: number(options.remove("--max-height"))?,
                    audio_language: options.remove("--audio-language").map(text).transpose()?,
                    speed_limit_bps: number(options.remove("--speed-limit"))?,
                }
            } else {
                Command::GrabberCreate {
                    url,
                    directory: required_path(
                        options.remove("--dir").ok_or(swoop_i18n::tr!("grabber-create 需要 --dir"))?,
                    )?,
                    max_depth: number(options.remove("--depth"))?,
                    max_pages: number(options.remove("--pages"))?,
                    max_bytes: number(options.remove("--bytes"))?,
                    concurrency: number(options.remove("--concurrency"))?,
                }
            }
        }
        _ => return Err(swoop_i18n::tr!("未知命令").into()),
    };
    finish(args)?;
    Ok(result)
}

fn number<T: std::str::FromStr>(value: Option<OsString>) -> Result<Option<T>, String> {
    value.map(|v| text(v)?.parse().map_err(|_| swoop_i18n::tr!("选项需要范围内的整数").into())).transpose()
}

pub fn run(args: impl IntoIterator<Item = OsString>) -> u8 {
    swoop_i18n::set_language(preferred_language());
    let invocation = match parse(args) {
        Ok(invocation) => invocation,
        Err(error) => {
            print_json(&instance::failure("usage", &error));
            return 2;
        }
    };
    match invocation {
        Invocation::Help(json) => {
            if json {
                print_json(&serde_json::json!({"ok":true,"data":{"help":help()}}));
            } else {
                print_text(&help());
            }
            0
        }
        Invocation::Version(json) => {
            if json {
                print_json(&serde_json::json!({"ok":true,"data":{"version":env!("CARGO_PKG_VERSION")}}));
            } else {
                print_text(concat!("swoop ", env!("CARGO_PKG_VERSION"), "\n"));
            }
            0
        }
        Invocation::Browsers { json, action } => browsers::run(action, json),
        Invocation::Request { data, command } => {
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(_) => {
                    print_json(&instance::failure("unavailable", swoop_i18n::tr!("无法初始化本机控制客户端")));
                    return 3;
                }
            };
            match runtime.block_on(instance::send(&data, &command, false)) {
                Ok(response) => {
                    let code = if response.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
                        0
                    } else if response["error"]["code"] == "unconfirmed" {
                        3
                    } else {
                        4
                    };
                    print_json(&response);
                    code
                }
                Err(error) => {
                    print_json(&instance::failure("unavailable", &error));
                    3
                }
            }
        }
    }
}

/// One JSON document per line on stdout.
pub fn print_json(value: &serde_json::Value) {
    write_stdout(&format!("{value}\n"), true);
}

/// Human-readable output, written as given.
pub fn print_text(text: &str) {
    write_stdout(text, false);
}

fn write_stdout(text: &str, json: bool) {
    use std::io::Write;
    #[cfg(windows)]
    let redirected = redirected_bytes(text, json);
    #[cfg(not(windows))]
    let redirected: Option<Vec<u8>> = {
        let _ = json;
        None
    };
    let mut stdout = std::io::stdout().lock();
    // A reader that closed the pipe early has what it wanted; there is nowhere left to report to.
    let _ = stdout.write_all(redirected.as_deref().unwrap_or(text.as_bytes())).and_then(|()| stdout.flush());
}

/// What to write when stdout is not a console on Windows; `None` means the text as it is.
///
/// A console needs nothing: the standard library writes UTF-16 through WriteConsoleW, whatever
/// the code page. A pipe or file carries no encoding, and its reader assumes the console code
/// page (PowerShell, cmd `for /f`) or the ANSI code page (Python `text=True`), rarely UTF-8.
/// JSON therefore stays ASCII with `\u` escapes, which every code page and every JSON parser
/// reads the same; plain text follows the Windows convention of the console output code page.
#[cfg(windows)]
fn redirected_bytes(text: &str, json: bool) -> Option<Vec<u8>> {
    use windows_sys::Win32::System::Console::{GetConsoleMode, GetConsoleOutputCP, GetStdHandle, STD_OUTPUT_HANDLE};
    const UTF8: u32 = 65001;
    let mut mode = 0;
    if text.is_ascii() || unsafe { GetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), &mut mode) } != 0 {
        return None;
    }
    if json {
        return Some(ascii_json(text).into_bytes());
    }
    // Zero: no console is attached, so there is no code page a reader could be assuming.
    let code_page = unsafe { GetConsoleOutputCP() };
    if code_page == 0 || code_page == UTF8 {
        return None;
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    let convert = |bytes: &mut [u8]| unsafe {
        WideCharToMultiByte(
            code_page,
            0,
            wide.as_ptr(),
            wide.len() as i32,
            if bytes.is_empty() { std::ptr::null_mut() } else { bytes.as_mut_ptr() },
            bytes.len() as i32,
            std::ptr::null(),
            std::ptr::null_mut(),
        )
    };
    let mut bytes = vec![0; usize::try_from(convert(&mut [])).ok().filter(|length| *length > 0)?];
    let written = usize::try_from(convert(&mut bytes)).ok().filter(|length| *length > 0)?;
    bytes.truncate(written);
    Some(bytes)
}

/// Non-ASCII characters occur only inside JSON strings, where `\uXXXX` per UTF-16 unit is equivalent.
#[cfg(any(windows, test))]
fn ascii_json(json: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(json.len());
    let mut units = [0; 2];
    for character in json.chars() {
        if character.is_ascii() {
            out.push(character);
        } else {
            for unit in character.encode_utf16(&mut units) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// Attach only for arguments passed to the GUI executable. The separate console
/// binary remains the supported Windows scripting entry, including exit codes.
pub fn attach_parent_console() {
    #[cfg(windows)]
    unsafe {
        use std::os::windows::io::IntoRawHandle;
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Console::{
            ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        };
        // A redirected handle (`swoop.exe status > file`) is already valid and stays as it is.
        let missing = |id| {
            let handle = GetStdHandle(id);
            handle.is_null() || handle == INVALID_HANDLE_VALUE
        };
        if (!missing(STD_OUTPUT_HANDLE) && !missing(STD_ERROR_HANDLE)) || AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        // A GUI-subsystem process starts without standard handles and attaching does not
        // promise to create them: bind the missing ones to the console's screen buffer.
        for id in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            if missing(id)
                && let Ok(console) = std::fs::OpenOptions::new().read(true).write(true).open("CONOUT$")
            {
                // Owned by the process from here on; closed when it exits.
                SetStdHandle(id, console.into_raw_handle());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mms_requires_explicit_duration_and_mkv_without_accepting_credentials() {
        let mkv = std::env::temp_dir().join("media.mkv").to_string_lossy().into_owned();
        let mp4 = std::env::temp_dir().join("media.mp4").to_string_lossy().into_owned();
        for scheme in ["mms", "mmsh", "mmst"] {
            let command = vec![
                format!("{scheme}://media.test/live"),
                "--output".into(),
                mkv.clone(),
                "--duration".into(),
                "10".into(),
            ];
            assert!(
                parse_desktop("media-add", command.into_iter().map(OsString::from).collect())
                    .unwrap()
                    .validate()
                    .is_ok()
            );
        }
        for args in [
            vec!["mms://media.test/live", "--output", &mp4, "--duration", "10"],
            vec!["mms://media.test/live", "--output", &mkv],
            vec!["mms://user:password@media.test/live", "--output", &mkv, "--duration", "10"],
        ] {
            let result = parse_desktop("media-add", args.into_iter().map(OsString::from).collect())
                .and_then(|command| command.validate());
            assert!(result.is_err());
        }
    }
    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }
    #[test]
    fn strict_parser_and_absolute_paths() {
        assert_eq!(parse(args(&["--json", "--help"])).unwrap(), Invocation::Help(true));
        assert!(parse(args(&["pause", "0"])).is_err());
        assert!(parse(args(&["status", "ignored"])).is_err());
        assert!(matches!(parse(args(&["quit"])).unwrap(), Invocation::Request { command: Command::Quit, .. }));
        assert!(parse(args(&["quit", "now"])).is_err());
        assert!(Command::Quit.desktop(), "quit runs on the UI thread");
        assert!(parse(args(&["add", "file:///tmp/a"])).is_err());
        assert!(parse(args(&["add", "https://user:password@example.com/a"])).is_err());
        assert!(parse(args(&["add", "https://example.com/a", "--dir", "a", "--dir", "b"])).is_err());
        let Invocation::Request { data, command: Command::Add { directory: Some(directory), queue, .. } } =
            parse(args(&[
                "--data-dir",
                "状态 空间",
                "add",
                "https://example.com/a",
                "--dir",
                "下载 空间",
                "--queue",
                "3",
            ]))
            .unwrap()
        else {
            panic!("add request");
        };
        assert!(data.is_absolute() && directory.is_absolute());
        assert_eq!(queue, Some(3));
    }
    #[test]
    fn global_options_belong_before_the_command_and_values_are_never_swallowed() {
        assert_eq!(parse(args(&["--json"])).unwrap(), Invocation::Help(true));
        assert_eq!(parse(args(&["--json", "--version"])).unwrap(), Invocation::Version(true));
        assert!(matches!(
            parse(args(&["--json", "--data-dir", "状态", "browsers", "list"])).unwrap(),
            Invocation::Browsers { json: true, action: browsers::Action::List }
        ));
        // After the command these tokens are ordinary values, kept exactly as written.
        let Invocation::Request { command: Command::Add { name, directory, .. }, .. } =
            parse(args(&["add", "https://example.com/a", "--name", "--json", "--dir", "--data-dir"])).unwrap()
        else {
            panic!("add request");
        };
        assert_eq!(name.as_deref(), Some("--json"));
        assert!(directory.unwrap().ends_with("--data-dir"));
        assert!(matches!(
            parse(args(&["grabber-open", "--data-dir"])).unwrap(),
            Invocation::Request { command: Command::GrabberOpen { directory }, .. } if directory.ends_with("--data-dir")
        ));
        // In an option position they are rejected with the reason, not silently applied.
        for values in [
            vec!["status", "--json"],
            vec!["--help", "--json"],
            vec!["--version", "--json"],
            vec!["browsers", "list", "--json"],
            vec!["browsers", "install", "--all", "--json"],
            vec!["add", "https://example.com/a", "--json"],
            vec!["conflict-policy", "--json"],
            vec!["media-status", "--json"],
            vec!["pause", "1", "--data-dir", "状态"],
            vec!["grabber-run", "--lang", "en-US"],
            vec!["media-add", "https://example.test/a.m3u8", "--json", "--output", "a.mp4"],
        ] {
            let error = parse(args(&values)).unwrap_err();
            assert!(GLOBAL_OPTIONS.iter().any(|option| error.contains(option)), "{values:?}: {error}");
        }
        for values in [vec!["--data-dir"], vec!["--data-dir", ""], vec!["--lang"], vec!["--lang", "fr-FR"]] {
            assert!(parse(args(&values)).is_err(), "{values:?}");
        }
        for (value, language) in [
            ("zh-CN", Language::Chinese),
            ("zh", Language::Chinese),
            ("en-US", Language::English),
            ("EN", Language::English),
        ] {
            assert_eq!(parse_language(value), Some(language));
        }
    }
    #[test]
    fn exit_and_quit_ask_the_desktop_to_quit() {
        for name in ["exit", "quit"] {
            assert!(matches!(parse(args(&[name])).unwrap(), Invocation::Request { command: Command::Quit, .. }));
            assert!(parse(args(&[name, "now"])).is_err());
        }
    }
    #[test]
    fn add_collects_request_headers_from_options_and_files() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("请求头 文件.txt");
        std::fs::write(&file, "\u{feff}X-Token: from-file\r\n\r\n  Accept-Language :  zh-CN  \r\n").unwrap();
        let file = file.to_string_lossy().into_owned();
        let Invocation::Request { command, .. } = parse(args(&[
            "add",
            "https://example.com/a",
            "--header",
            "X-One: 1: still value",
            "--cookie",
            "session=abc; theme=dark",
            "--header-file",
            &file,
            "--referer",
            "https://example.com/page",
            "--user-agent",
            "Agent/1.0",
            "--header",
            "X-One: 2",
        ]))
        .unwrap() else {
            panic!("add request");
        };
        assert_eq!(
            serde_json::to_value(&command).unwrap()["headers"],
            serde_json::json!([
                ["X-One", "1: still value"],
                ["Cookie", "session=abc; theme=dark"],
                ["X-Token", "from-file"],
                ["Accept-Language", "zh-CN"],
                ["Referer", "https://example.com/page"],
                ["User-Agent", "Agent/1.0"],
                ["X-One", "2"],
            ])
        );

        let malformed = directory.path().join("malformed.txt");
        std::fs::write(&malformed, "X-A: 1\nnever-shown-secret\n").unwrap();
        let utf16 = directory.path().join("utf16.txt");
        std::fs::write(&utf16, [0xff, 0xfe, b'X', 0, b':', 0, b'1', 0]).unwrap();
        let oversized = directory.path().join("oversized.txt");
        std::fs::write(&oversized, format!("X-A: {}\n", "v".repeat(MAX_HEADER_FILE as usize))).unwrap();
        let missing = directory.path().join("missing.txt");
        let path = |path: &std::path::Path| path.to_string_lossy().into_owned();
        let (malformed, utf16, oversized, missing) = (path(&malformed), path(&utf16), path(&oversized), path(&missing));
        for values in [
            vec!["--header", "never-shown-secret"],
            vec!["--header", ": never-shown-secret"],
            vec!["--header", "X-A:"],
            vec!["--header"],
            vec!["--header", "Range: bytes=0-1"],
            vec!["--header", "X-A: line\nnever-shown-secret"],
            vec!["--cookie", "a=1", "--cookie", "never-shown-secret"],
            vec!["--cookie", "a=1", "--header", "cookie: never-shown-secret"],
            vec!["--referer", "https://a.test/", "--referer", "https://never-shown-secret.test/"],
            vec!["--user-agent", "a", "--user-agent", "never-shown-secret"],
            vec!["--header-file", &malformed],
            vec!["--header-file", &utf16],
            vec!["--header-file", &oversized],
            vec!["--header-file", &missing],
        ] {
            let mut arguments = vec!["add", "https://example.com/a"];
            arguments.extend(values.iter().copied());
            let error = parse(args(&arguments)).unwrap_err();
            assert!(!error.contains("never-shown-secret"), "{values:?}: {error}");
        }
        assert!(parse(args(&["add", "ftp://example.test/file.zip", "--cookie", "a=1"])).is_err());
    }
    #[test]
    fn redirected_json_is_plain_ascii_and_still_the_same_document() {
        let value = serde_json::json!({"name":"文件 名.bin","emoji":"😀","path":"C:\\下载\\a\"b","ascii":"plain\n"});
        let escaped = ascii_json(&value.to_string());
        assert!(escaped.is_ascii(), "{escaped}");
        assert!(escaped.contains("\\u6587\\u4ef6") && escaped.contains("\\ud83d\\ude00"), "{escaped}");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&escaped).unwrap(), value);
    }
    #[test]
    fn ftp_add_is_supported_without_url_credentials_or_media_protocol_expansion() {
        for url in ["ftp://example.test/file.zip", "ftps://example.test/file.zip"] {
            assert!(matches!(
                parse(args(&["add", url])).unwrap(),
                Invocation::Request { command: Command::Add { .. }, .. }
            ));
            assert!(parse(args(&["media-add", url, "--output", "a.mp4"])).is_err());
        }
        for url in [
            "ftp://user:secret@example.test/file.zip",
            "ftp://@example.test/file.zip",
            "ftp://example.test/dir/",
            "ftp://example.test/file;type=a",
        ] {
            assert!(parse(args(&["add", url])).is_err());
        }
    }
    #[test]
    fn media_and_grabber_arguments_are_strict_and_paths_are_absolute() {
        for values in [
            vec!["media-add", "https://example.test/a.m3u8"],
            vec!["media-add", "https://example.test/a.m3u8", "--output", "a.mp4", "--duration", "0"],
            vec!["media-add", "https://example.test/a.m3u8", "--output", "a.mp4", "--max-height", "9000"],
            vec!["media-add", "https://example.test/a.m3u8", "--output", "a.mp4", "--audio-language", "en\r\n"],
            vec!["media-add", "https://user:pass@example.test/a.m3u8", "--output", "a.mp4"],
            vec!["media-status", "0"],
            vec!["media-stop", "1", "extra"],
            vec!["media-retry", "-2"],
            vec!["grabber-create", "https://example.test/", "--dir", "a", "--pages", "0"],
            vec!["grabber-create", "https://example.test/", "--dir", "a", "--concurrency", "17"],
            vec!["grabber-create", "https://example.test/", "--dir", "a", "--depth", "101"],
            vec!["grabber-create", "https://example.test/", "--dir", "a", "--bytes", "0"],
            vec!["grabber-open", ""],
            vec!["grabber-run", "unexpected"],
        ] {
            assert!(parse(args(&values)).is_err(), "{values:?}");
        }
        let Invocation::Request { command: Command::MediaAdd { output, duration, max_height, .. }, .. } =
            parse(args(&[
                "media-add",
                "https://example.test/a.m3u8",
                "--output",
                "中文 输出/a.mkv",
                "--duration",
                "30",
                "--max-height",
                "720",
            ]))
            .unwrap()
        else {
            panic!("media command");
        };
        assert!(output.is_absolute());
        assert_eq!(duration, Some(30));
        assert_eq!(max_height, Some(720));
        assert!(matches!(
            parse(args(&["media-status"])).unwrap(),
            Invocation::Request { command: Command::MediaStatus { id: None }, .. }
        ));
        assert!(matches!(
            parse(args(&["grabber-create", "https://example.test/", "--dir", "项目", "--depth", "0"])).unwrap(),
            Invocation::Request { command: Command::GrabberCreate { max_depth: Some(0), .. }, .. }
        ));
    }
    #[test]
    fn conflict_actions_require_an_explicit_non_ask_resolution() {
        for values in [
            vec!["resolve", "0", "--action", "rename"],
            vec!["resolve", "1", "--action", "ask"],
            vec!["media-resolve", "1", "--action", "ask"],
            vec!["resolve", "1", "overwrite"],
            vec!["conflict-policy", "unknown"],
            vec!["conflict-policy", "ask", "rename"],
        ] {
            assert!(parse(args(&values)).is_err(), "{values:?}");
        }
        assert!(matches!(
            parse(args(&["resolve", "7", "--action", "overwrite"])).unwrap(),
            Invocation::Request { command: Command::Resolve { id: 7, action: ConflictAction::Overwrite }, .. }
        ));
        assert!(matches!(
            parse(args(&["conflict-policy"])).unwrap(),
            Invocation::Request { command: Command::ConflictPolicy { policy: None }, .. }
        ));
        assert!(matches!(
            parse(args(&["conflict-policy", "ask"])).unwrap(),
            Invocation::Request { command: Command::ConflictPolicy { policy: Some(ConflictAction::Ask) }, .. }
        ));
        assert!(matches!(
            parse(args(&["media-resolve", "7", "--action", "skip"])).unwrap(),
            Invocation::Request { command: Command::MediaResolve { id: 7, action: ConflictAction::Skip }, .. }
        ));
    }
    #[test]
    fn media_rate_cli_accepts_zero_and_rejects_invalid_limits() {
        let output = std::env::temp_dir().join("media-rate-fixture.mp4").to_string_lossy().into_owned();
        let Invocation::Request { command: Command::MediaAdd { speed_limit_bps, .. }, .. } = parse(args(&[
            "media-add",
            "https://media.test/playlist.m3u8",
            "--output",
            &output,
            "--speed-limit",
            "65536",
        ]))
        .unwrap() else {
            panic!("expected media-add");
        };
        assert_eq!(speed_limit_bps, Some(65536));
        for value in ["0", "1", "18446744073709551615"] {
            assert!(matches!(
                parse(args(&["media-limit", "1", value])).unwrap(),
                Invocation::Request { command: Command::MediaLimit { .. }, .. }
            ));
        }
        for values in [
            vec!["media-limit", "0", "1"],
            vec!["media-limit", "1", "-1"],
            vec!["media-limit", "1", "NaN"],
            vec!["media-limit", "1"],
            vec!["media-limit", "1", "0", "extra"],
        ] {
            assert!(parse(args(&values)).is_err(), "{values:?}");
        }
    }
}
