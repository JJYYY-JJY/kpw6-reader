//! `kpw6 pica ...`: log in to PicACG with your own account, browse, and read chapters online
//! (pages are downloaded as the reader needs them and cached on the Kindle).
//!
//! Everything lives in the data directory (default /mnt/us/kpw6/pica on the Kindle, override
//! with $KPW6_PICA_DIR):
//!   token        the login token (the password itself is never stored)
//!   net.conf     network settings (`kpw6 pica net`)
//!   list.txt     the last listing, so `read 3` means its 3rd comic
//!   last-ep.txt  the chapter last read per comic
//!   cache/ID/EP/ downloaded pages (0001.jpg, ...) and pages.tsv, so a fully downloaded chapter
//!                reads offline; `kpw6 flip` also opens these directories directly

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, IsTerminal};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::book::{self, Fetch, Page, Remote};
use crate::pica::{self, Client, Comic, Error, Listing, Net};
use crate::progress::Progress;

const HELP: &str = "\
kpw6 pica ui                      屏幕上的哔咔（从 Kindle 图书馆里的“哔咔漫画”打开；
                                  手动：sh /mnt/us/kpw6/kpw6-run.sh /mnt/us/kpw6/kpw6 pica ui）
kpw6 pica shot 画面 输出.png      把 ui 的一个画面画进 PNG（不画屏，调试用）
kpw6 pica login [邮箱]            输入密码登录（密码不回显、不保存，只保存令牌；SSH 请加 -t）
kpw6 pica logout                  删除保存的令牌
kpw6 pica me                      账号信息（顺便检查登录是否有效）
kpw6 pica punch                   打卡
kpw6 pica search 关键词... [--page N] [--sort dd|da|ld|vd]（最新/最旧/最多爱心/最多观看）
kpw6 pica fav [--page N] [--sort dd|da]  我的收藏
kpw6 pica rank [24h|7d|30d]       排行榜
kpw6 pica random                  随机本子
kpw6 pica knights                 骑士榜（最近上传最多的人）
kpw6 pica shape 路径              某个 GET 接口返回的结构（只有键名、类型和数组长度，没有内容）
kpw6 pica cats                    分类列表
kpw6 pica cat 分类名 [--page N] [--sort …]   某个分类的漫画
kpw6 pica tag 标签 [--page N] [--sort …]     某个标签的漫画
kpw6 pica author 作者 [--page N] [--sort …]  某个作者的漫画
kpw6 pica uploader 漫画 [--page N] [--sort …] 上传这本的人上传的漫画
kpw6 pica info 漫画               详情和章节列表
kpw6 pica comments 漫画 [--page N]  评论（每页 20 条，第 1 页先列置顶的）
kpw6 pica read 漫画 [话] [阅读器选项]   在线阅读（默认上次读到的那话，没有就第 1 话）；
                                  要接管屏幕：sh /mnt/us/kpw6/kpw6-run.sh /mnt/us/kpw6/kpw6 pica read ...
kpw6 pica sim 漫画 [话] [sim 选项]     同上，但不画屏（测试下载和预取）
kpw6 pica get 漫画 [话|A-B|all]   下载到缓存，之后可离线读（默认 all）
kpw6 pica cache [rm 漫画id]       缓存里的漫画（大小、完整的话数）和剩余空间；rm 删掉一本的缓存
kpw6 pica net [ip=1|2|地址|off] [proxy=http://…|socks5://…|off] [quality=original|high|medium|low]
                                  查看/修改网络设置；不带参数时测试连通性
“漫画”可以是 24 位 id，也可以是上一次 search/fav/rank 列表里的序号。";

pub fn main(args: &[String]) -> Result<(), String> {
    let (cmd, rest) = match args.split_first() {
        Some((c, r)) => (c.as_str(), r),
        None => ("help", &[][..]),
    };
    let dir = data_dir();
    match cmd {
        "login" => login(&dir, rest),
        "logout" => {
            match std::fs::remove_file(dir.join("token")) {
                Ok(()) => outln!("已删除令牌"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => outln!("没有保存的令牌"),
                Err(e) => return Err(format!("没能删除令牌：{e}")),
            }
            Ok(())
        }
        "me" => me(&dir),
        "punch" => {
            let d = client(&dir, true)?.punch_in()?;
            outln!("打卡：{}", d.get("res").and_then(|r| r.get("status")).and_then(|s| s.as_str()).unwrap_or("已提交"));
            Ok(())
        }
        "search" => {
            let (page, sort, words) = page_opt(rest)?;
            if words.is_empty() {
                return Err("search 需要关键词".into());
            }
            show_listing(&dir, &client(&dir, true)?.search(&words.join(" "), page, &sort)?)
        }
        "fav" => {
            let (page, sort, _) = page_opt(rest)?;
            show_listing(&dir, &client(&dir, true)?.favourites(page, &sort)?)
        }
        "rank" => {
            let tt = match rest.first().map(String::as_str).unwrap_or("24h") {
                "24h" | "H24" => "H24",
                "7d" | "D7" => "D7",
                "30d" | "D30" => "D30",
                o => return Err(format!("排行榜只有 24h / 7d / 30d，不是 {o}")),
            };
            show_listing(&dir, &client(&dir, true)?.ranking(tt)?)
        }
        "random" => show_listing(&dir, &client(&dir, true)?.random()?),
        "knights" => {
            for (i, u) in client(&dir, true)?.knights()?.comics.iter().enumerate() {
                outln!("{:3}. {} — {}  {}", i + 1, u.title, u.author, u.id);
            }
            Ok(())
        }
        // The shape of any GET reply, without its values (to check what a server sends).
        "shape" => {
            let path = rest.first().ok_or("用法：kpw6 pica shape 路径（比如 comics/random）")?;
            outln!("{}", shape(&client(&dir, true)?.call("GET", path, None)?, 0));
            Ok(())
        }
        "ui" => crate::pica_ui::run(&dir, rest),
        "shot" => crate::pica_ui::shot(&dir, rest),
        "info" => info(&dir, rest),
        "comments" => {
            let (page, _, words) = page_opt(rest)?;
            let id = resolve_comic(&dir, words.first().ok_or("用法：kpw6 pica comments 漫画 [--page N]")?)?;
            let c = client(&dir, true)?.comments(&id, page)?;
            for m in &c.items {
                outln!(
                    "{}{} Lv.{} {} ♥{}：{}",
                    if m.top { "[置顶] " } else { "" },
                    m.user,
                    m.level,
                    m.date,
                    m.likes,
                    m.content.replace('\n', " / ")
                );
            }
            outln!("第 {}/{} 页，共 {} 条（这页 {} 条）", c.page, c.pages, c.total, c.items.len());
            Ok(())
        }
        "cats" => {
            for (i, c) in client(&dir, true)?.categories()?.iter().enumerate() {
                outln!("{:3}. {c}", i + 1);
            }
            Ok(())
        }
        "cat" | "tag" | "author" => {
            let (page, sort, words) = page_opt(rest)?;
            let name = words.join(" ");
            if name.is_empty() {
                return Err(format!("用法：kpw6 pica {cmd} 名字 [--page N]"));
            }
            let kind = match cmd {
                "cat" => "c",
                "tag" => "t",
                _ => "a",
            };
            show_listing(&dir, &client(&dir, true)?.comics_by(kind, &name, page, &sort)?)
        }
        // The comics of whoever uploaded this one.
        "uploader" => {
            let (page, sort, words) = page_opt(rest)?;
            let id = resolve_comic(&dir, words.first().ok_or("用法：kpw6 pica uploader 漫画 [--page N]")?)?;
            let c = client(&dir, true)?;
            let (comic, _) = c.comic(&id)?;
            if comic.uploader.0.is_empty() {
                return Err("这本漫画没有上传者信息".into());
            }
            outln!("上传者：{}", comic.uploader.1);
            show_listing(&dir, &c.comics_by("ca", &comic.uploader.0, page, &sort)?)
        }
        // Debugging: the raw JSON of a GET endpoint.
        "api" => {
            let path = rest.first().ok_or("用法：kpw6 pica api 路径")?;
            let v = client(&dir, true)?.call("GET", path, None)?;
            let text = serde_json::to_string_pretty(&v).unwrap_or_default();
            outln!(
                "{}",
                text.chars().take(rest.get(1).and_then(|n| n.parse().ok()).unwrap_or(4000)).collect::<String>()
            );
            Ok(())
        }
        "read" | "sim" => read(&dir, rest, cmd == "sim"),
        "get" => get(&dir, rest),
        "cache" => cache_cmd(&dir, rest),
        "net" => net(&dir, rest),
        "help" | "-h" | "--help" => {
            outln!("{HELP}");
            Ok(())
        }
        _ => {
            outln!("{HELP}");
            Err(format!("没有这个命令：{cmd}"))
        }
    }
}

pub(crate) fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("KPW6_PICA_DIR") {
        return PathBuf::from(d);
    }
    if Path::new("/mnt/us/kpw6").is_dir() {
        return PathBuf::from("/mnt/us/kpw6/pica");
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/share/kpw6/pica")
}

/// Replace a small state file whole (see `atomic::write`).
pub(crate) fn save(path: &Path, text: &str) -> Result<(), String> {
    crate::atomic::write(path, text.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
}

/// The settings in net.conf alone: what a change is made to and saved from ($KPW6_PICA_API is
/// for this run only and never goes into the file).
///
/// A line that cannot be used (edited by hand on the Kindle's USB drive, say) is skipped, so
/// the app still opens and downloaded comics still read; each one is logged.
fn load_net_file(dir: &Path) -> Net {
    let (net, bad) = read_net_file(dir);
    for b in &bad {
        elog!("{b}（跳过）");
    }
    net
}

/// net.conf's settings, and what in it could not be used (each skipped).
fn read_net_file(dir: &Path) -> (Net, Vec<String>) {
    let mut net = Net::default();
    let mut bad = Vec::new();
    match crate::atomic::read_text(&dir.join("net.conf")) {
        Ok(text) => {
            for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
                let r = line
                    .split_once('=')
                    .ok_or(format!("看不懂这一行：{line}"))
                    .and_then(|(k, v)| set_net(&mut net, k.trim(), v.trim()));
                if let Err(e) = r {
                    bad.push(format!("net.conf: {e}"));
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => bad.push(format!("net.conf: {e}")),
    }
    if net.ip.is_some() && net.proxy.is_some() {
        bad.push("net.conf: ip（分流）和 proxy 只能用一个，先不用 ip".into());
        net.ip = None;
    }
    (net, bad)
}

/// What in net.conf cannot be used (and is skipped), for the app to say once.
pub(crate) fn net_problems(dir: &Path) -> Vec<String> {
    read_net_file(dir).1
}

/// The network settings in effect: net.conf, with $KPW6_PICA_API over its api.
pub(crate) fn load_net(dir: &Path) -> Net {
    let mut net = load_net_file(dir);
    if let Some(api) = std::env::var_os("KPW6_PICA_API") {
        net.api = api.to_string_lossy().into_owned();
    }
    net
}

/// The network settings the settings screen cycles through: (key, [(value, shown)]).
/// (key, label, [(value, shown)]) of one network setting.
pub(crate) type NetItem = (&'static str, &'static str, &'static [(&'static str, &'static str)]);
pub(crate) const NET_ITEMS: [NetItem; 2] = [
    ("quality", "图片质量", &[("original", "原图"), ("high", "高"), ("medium", "中"), ("low", "低（省流量、省空间）")]),
    ("ip", "线路", &[("off", "直连"), ("1", "分流 1"), ("2", "分流 2")]),
];

/// The value of network setting `key` as NET_ITEMS names it ("" for one it does not list).
pub(crate) fn net_value(net: &Net, key: &str) -> String {
    match key {
        "quality" => net.quality.clone(),
        "ip" => match net.ip.map(|i| i.to_string()) {
            None => "off".into(),
            Some(i) => pica::LINES.iter().position(|l| *l == i).map(|k| (k + 1).to_string()).unwrap_or_default(),
        },
        _ => String::new(),
    }
}

/// Network setting `key` set to the next of its choices, saved; returns the net.conf text.
pub(crate) fn cycle_net(dir: &Path, key: &str) -> Result<Net, String> {
    let (_, _, choices) = NET_ITEMS.iter().find(|i| i.0 == key).ok_or("没有这个网络设置")?;
    let mut n = load_net_file(dir);
    if key == "ip" && n.proxy.is_some() {
        return Err("已经设置了代理（proxy），线路用不上；要改请在命令行：kpw6 pica net proxy=off".into());
    }
    let now = net_value(&n, key);
    let k = choices.iter().position(|c| c.0 == now).map_or(0, |k| (k + 1) % choices.len());
    set_net(&mut n, key, choices[k].0)?;
    save(&dir.join("net.conf"), &net_text(&n))?;
    Ok(load_net(dir))
}

fn set_net(net: &mut Net, k: &str, v: &str) -> Result<(), String> {
    let off = v.is_empty() || v == "off";
    match k {
        "ip" => {
            net.ip = match v {
                _ if off => None,
                "1" | "2" => Some(pica::LINES[(v == "2") as usize].parse().unwrap()),
                _ => Some(v.parse::<IpAddr>().map_err(|_| format!("ip 要填 1、2、IP 地址或 off，不是 {v}"))?),
            }
        }
        "proxy" => {
            net.proxy = if off {
                None
            } else if ["http://", "https://", "socks5://", "socks4://", "socks4a://"].iter().any(|p| v.starts_with(p)) {
                // One the HTTP client would turn down would stop every request, so not here.
                ureq::Proxy::new(v).map_err(|e| format!("代理地址 {v} 用不了：{e}"))?;
                Some(v.to_string())
            } else {
                return Err(format!("proxy 要以 http:// 或 socks5:// 开头，不是 {v}"));
            }
        }
        // The server to talk to (tests point it at a local one; $KPW6_PICA_API wins over it).
        "api" => net.api = api_url(v)?,
        "quality" => {
            if !["original", "high", "medium", "low"].contains(&v) {
                return Err(format!("quality 只能是 original/high/medium/low，不是 {v}"));
            }
            net.quality = v.to_string();
        }
        _ => return Err(format!("没有 {k} 这个设置（可用：ip、proxy、quality、api）")),
    }
    Ok(())
}

/// The server address of an api= line, ending in '/', or why it cannot be used. One no request
/// could reach (no host, a bad port, a space) would only show as a network error on every page,
/// sending the reader to check the Wi-Fi rather than net.conf, so it is skipped instead.
fn api_url(v: &str) -> Result<String, String> {
    let bad = |why: &str| format!("api={v} 用不了：{why}");
    let scheme = ["http://", "https://"]
        .into_iter()
        .find(|s| v.get(..s.len()).is_some_and(|p| p.eq_ignore_ascii_case(s)))
        .ok_or_else(|| bad("要以 http:// 或 https:// 开头"))?;
    let rest = &v[scheme.len()..];
    let url = format!("{scheme}{rest}{}", if rest.ends_with('/') { "" } else { "/" });
    let uri: ureq::http::Uri = url.parse().map_err(|_| bad("不是一个网址"))?;
    let auth = uri.authority().ok_or_else(|| bad("没有服务器名"))?;
    if uri.host().is_none_or(str::is_empty) || auth.as_str().contains('@') {
        return Err(bad("没有服务器名"));
    }
    let after_host = auth.as_str().rsplit(']').next().unwrap_or_default();
    if after_host.contains(':') && auth.port_u16().is_none_or(|p| p == 0) {
        return Err(bad("端口不对"));
    }
    if uri.query().is_some() {
        return Err(bad("不能带 ?"));
    }
    Ok(url)
}

/// net.conf's text for `net` (api= only when it is not the usual server).
/// Keep a new login's token. The favourites saved for offline (cache/lists/fav.tsv) may be
/// another account's: they go, and the next online 我的收藏 saves this one's.
pub(crate) fn save_token(dir: &Path, token: &str) -> Result<(), String> {
    save(&dir.join("token"), token)?;
    let _ = std::fs::remove_file(dir.join("cache").join("lists").join("fav.tsv"));
    Ok(())
}

pub(crate) fn net_text(net: &Net) -> String {
    let api = if net.api == pica::API { String::new() } else { format!("api={}\n", net.api) };
    format!(
        "ip={}\nproxy={}\nquality={}\n{api}",
        net.ip.map(|i| i.to_string()).unwrap_or_else(|| "off".into()),
        net.proxy.as_deref().unwrap_or("off"),
        net.quality
    )
}

pub(crate) fn client(dir: &Path, need_login: bool) -> Result<Client, String> {
    let token = std::fs::read_to_string(dir.join("token")).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    if need_login && token.is_none() {
        return Err(Error::Auth("没有保存的令牌".into()).to_string());
    }
    Ok(Client::new(load_net(dir), token)?)
}

fn read_password() -> Result<String, String> {
    let stdin = std::io::stdin();
    let tty = stdin.is_terminal();
    let mut saved = None;
    if tty {
        eprint!("密码（不回显）: ");
        // SAFETY: plain termios calls on fd 0 with a zeroed struct that tcgetattr fills in.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) == 0 {
                saved = Some(t);
                t.c_lflag &= !libc::ECHO;
                libc::tcsetattr(0, libc::TCSANOW, &t);
            }
        }
    } else {
        elog!("（从标准输入读一行密码；想交互输入请用 ssh -t）");
    }
    let mut line = String::new();
    let r = stdin.lock().read_line(&mut line);
    if let Some(t) = saved {
        // SAFETY: restores the attributes read above.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) };
        elog!();
    }
    r.map_err(|e| format!("读密码失败：{e}"))?;
    let p = line.trim_end_matches(['\r', '\n']).to_string();
    if p.is_empty() {
        return Err("密码为空".into());
    }
    Ok(p)
}

fn login(dir: &Path, rest: &[String]) -> Result<(), String> {
    let email = match rest.first() {
        Some(e) => e.clone(),
        None => {
            eprint!("邮箱: ");
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line).map_err(|e| format!("读邮箱失败：{e}"))?;
            line.trim().to_string()
        }
    };
    if email.is_empty() {
        return Err("邮箱为空".into());
    }
    let password = read_password()?;
    let c = Client::new(load_net(dir), None)?;
    let token = c.login(&email, &password)?;
    drop(password);
    save_token(dir, &token)?;
    outln!("登录成功，令牌已保存到 {}", dir.join("token").display());
    if let Some(s) = pica::token_expires_in(&token) {
        outln!("令牌约 {} 天后过期，过期后重新 login 即可", s / 86_400);
    }
    me(dir)
}

fn me(dir: &Path) -> Result<(), String> {
    let u = client(dir, true)?.profile()?;
    let g =
        |k: &str| u.get(k).map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).unwrap_or_default();
    outln!(
        "{}  Lv.{}  经验 {}  {}{}",
        g("name"),
        g("level"),
        g("exp"),
        g("title"),
        if u.get("isPunched").and_then(|v| v.as_bool()) == Some(true) { "  今天已打卡" } else { "" }
    );
    Ok(())
}

/// `--page N` and `--sort dd|da|ld|vd` (default dd), and the other words.
fn page_opt(rest: &[String]) -> Result<(u64, String, Vec<String>), String> {
    let (mut page, mut sort, mut words) = (1, "dd".to_string(), Vec::new());
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        if a == "--page" {
            page = it.next().and_then(|p| p.parse().ok()).filter(|&p| p >= 1).ok_or("--page 要一个正整数")?;
        } else if a == "--sort" {
            sort = it
                .next()
                .filter(|s| pica::SORTS.iter().any(|x| x.0 == s.as_str()))
                .ok_or("--sort 是 dd（最新）/ da（最旧）/ ld（最多爱心）/ vd（最多观看）")?
                .clone();
        } else {
            words.push(a.clone());
        }
    }
    Ok((page, sort, words))
}

/// A JSON value's keys, types and array lengths, but none of its strings or numbers: what a
/// reply looks like without what it says. Arrays show their first item.
pub(crate) fn shape(v: &serde_json::Value, depth: usize) -> String {
    use serde_json::Value as V;
    match v {
        V::Null => "null".into(),
        V::Bool(_) => "bool".into(),
        V::Number(_) => "num".into(),
        V::String(_) => "str".into(),
        V::Array(a) if depth >= 6 => format!("[{}×…]", a.len()),
        V::Array(a) => format!("[{}×{}]", a.len(), a.first().map_or("-".into(), |x| shape(x, depth + 1))),
        V::Object(_) if depth >= 6 => "{…}".into(),
        V::Object(o) => format!(
            "{{{}}}",
            o.iter().map(|(k, x)| format!("{k}: {}", shape(x, depth + 1))).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn show_listing(dir: &Path, l: &Listing) -> Result<(), String> {
    if l.comics.is_empty() {
        outln!("（没有结果）");
        return Ok(());
    }
    for (i, c) in l.comics.iter().enumerate() {
        outln!("{:3}. {}", i + 1, line(c));
    }
    if l.pages > 1 {
        outln!("第 {}/{} 页，共 {} 本（--page N 翻页）", l.page, l.pages, l.total);
    }
    let text: String = l.comics.iter().map(|c| format!("{}\t{}\n", c.id, c.title.replace(['\t', '\n'], " "))).collect();
    save(&dir.join("list.txt"), &text)?;
    outln!("用序号或 id：kpw6 pica info 1 / kpw6 pica read 1");
    Ok(())
}

fn line(c: &Comic) -> String {
    let mut s = format!("{}{}", if c.finished { "[完] " } else { "" }, c.title);
    if !c.author.is_empty() {
        s += &format!(" — {}", c.author);
    }
    if c.eps > 0 || c.pages > 0 {
        s += &format!("  ({}话/{}页)", c.eps, c.pages);
    }
    if c.likes > 0 {
        s += &format!("  ♥{}", c.likes);
    }
    s + &format!("  {}", c.id)
}

/// A comic id, or a number from the last listing.
fn resolve_comic(dir: &Path, arg: &str) -> Result<String, String> {
    if arg.len() <= 3 && !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_digit()) {
        let n: usize = arg.parse().unwrap();
        let list = std::fs::read_to_string(dir.join("list.txt"))
            .map_err(|_| "还没有列表：先 search / fav / rank".to_string())?;
        return list
            .lines()
            .nth(n.wrapping_sub(1))
            .and_then(|l| l.split('\t').next())
            .map(String::from)
            .ok_or(format!("上一次列表里没有第 {n} 本"));
    }
    Ok(arg.to_string())
}

fn info(dir: &Path, rest: &[String]) -> Result<(), String> {
    let id = resolve_comic(dir, rest.first().ok_or("用法：kpw6 pica info 漫画")?)?;
    let c = client(dir, true)?;
    let (comic, raw) = c.comic(&id)?;
    outln!("{}", line(&comic));
    if !comic.categories.is_empty() {
        outln!("分类：{}", comic.categories.join("、"));
    }
    if let Some(d) = raw.get("description").and_then(|d| d.as_str()).filter(|d| !d.is_empty()) {
        outln!("简介：{}", d.replace('\n', " "));
    }
    let eps = c.eps(&id)?;
    let last = last_ep(dir, &id);
    for e in &eps {
        outln!("  {:4}  {}{}", e.order, e.title, if Some(e.order) == last { "   ← 上次读到" } else { "" });
    }
    outln!("阅读：kpw6 pica read {id} 话号");
    Ok(())
}

/// Comics remembered in recent.tsv (with their chapter counts, for 追更) and in last-ep.txt (the
/// chapter last read, which also keeps that chapter when the reading cache is trimmed): as many as
/// 追更 looks through, 50 pages of 我的收藏.
pub(crate) const COMICS_KEPT: usize = 1000;

pub(crate) fn last_ep_store(dir: &Path, id: &str) -> Progress {
    Progress::new(&dir.join("last-ep.txt"), &[format!("pica:{id}")]).keeping(COMICS_KEPT)
}

/// The chapter last opened of every comic read (comic id → chapter).
pub(crate) fn last_eps(dir: &Path) -> HashMap<String, u64> {
    crate::progress::Table::read(&dir.join("last-ep.txt"))
        .all()
        .filter_map(|(k, s)| Some((k.strip_prefix("pica:")?.to_string(), s.0 as u64)))
        .collect()
}

pub(crate) fn last_ep(dir: &Path, id: &str) -> Option<u64> {
    last_ep_store(dir, id).load().map(|(order, _, _)| order as u64)
}

/// The fetcher behind remote pages.
pub(crate) struct Images(pub(crate) Client);

impl Fetch for Images {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, String> {
        self.0.image(url)
    }
}

fn ext_of(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    match lower.rsplit('.').next() {
        Some("png") => "png",
        Some("webp") => "webp",
        Some("gif") => "gif",
        _ => "jpg",
    }
}

/// A page's file name in the cache as `chapter` writes it: at least four digits, then a known
/// image extension (`0001.jpg`). Anything else in a pages.tsv, such as a path, is not trusted.
fn page_file_ok(f: &str) -> bool {
    let Some((stem, ext)) = f.split_once('.') else { return false };
    stem.len() >= 4 && stem.bytes().all(|b| b.is_ascii_digit()) && matches!(ext, "jpg" | "png" | "webp" | "gif")
}

/// One page line of a pages.tsv: (file name, URL), if both look like what `chapter` writes.
fn page_entry(line: &str) -> Option<(String, String)> {
    let (f, u) = line.split_once('\t')?;
    // A damaged byte (read as U+FFFD) makes the line unusable: the list is fetched again.
    let url_ok = (u.starts_with("https://") || u.starts_with("http://"))
        && !u.chars().any(|c| c.is_control() || c == '\u{FFFD}');
    (page_file_ok(f) && url_ok).then(|| (f.to_string(), u.to_string()))
}

/// The chapter's page list: from its pages.tsv if it was fetched before (works offline), else
/// from the API (then saved). Returns the chapter title and (file name, URL) per page.
pub(crate) fn chapter(
    c: Option<&Client>,
    dir: &Path,
    id: &str,
    order: u64,
) -> Result<(String, Vec<(String, String)>), String> {
    let cdir = dir.join("cache").join(id).join(order.to_string());
    let manifest = cdir.join("pages.tsv");
    let stale = cdir.join(STALE);
    // Read lossily: a damaged byte in the title line must not cost a chapter that reads offline.
    let mut saved = None;
    if let Ok(text) = crate::atomic::read_text(&manifest) {
        let mut lines = text.lines();
        let title = lines.next().and_then(|l| l.strip_prefix("title\t")).unwrap_or_default().to_string();
        // A list with any line that is not a page entry is not used (it is fetched again).
        let pages: Option<Vec<(String, String)>> = lines.map(page_entry).collect();
        match pages {
            // A list whose images the server no longer has is asked for again when it can be
            // (the chapter was uploaded again); offline, or when that fails, it still reads.
            Some(pages) if !pages.is_empty() && (c.is_none() || !stale.exists()) => return Ok((title, pages)),
            Some(pages) if !pages.is_empty() => saved = Some((title, pages)),
            Some(_) => {}
            None => eprintln!("pica: {} has a bad line, fetching the page list again", manifest.display()),
        }
    }
    // What came of a chapter listed short (kept apart: it is not complete), for reading it
    // offline or when the server cannot be reached.
    let part = || -> Option<(String, Vec<(String, String)>)> {
        let text = crate::atomic::read_text(&cdir.join(PART)).ok()?;
        let mut lines = text.lines();
        let title = lines.next()?.strip_prefix("title\t")?.to_string();
        let pages: Vec<(String, String)> = lines.map(page_entry).collect::<Option<_>>()?;
        (!pages.is_empty()).then_some((title, pages))
    };
    let Some(c) = c else {
        return part().ok_or_else(|| "没有缓存的页面列表，需要联网".to_string());
    };
    // The stale list's pages, to tell which cached files are of the old upload.
    let before: Vec<(String, String)> = saved.as_ref().map(|s| s.1.clone()).unwrap_or_default();
    let (title, media, short) = match (c.pages(id, order), saved) {
        (Ok(got), _) => got,
        (Err(e), Some(saved)) => {
            eprintln!("pica: {id}/{order}: page list not fetched again ({e}), using the saved one");
            return Ok(saved);
        }
        (Err(e), None) => return part().ok_or_else(|| e.to_string()),
    };
    let pages: Vec<(String, String)> =
        media.iter().map(|m| (format!("{:04}.{}", m.at + 1, ext_of(&m.name)), m.url.clone())).collect();
    // Uploaded again: a page cached from the old list under a name the new one gives another
    // image (or drops) goes, or the old image would show (and count as downloaded) in its place.
    for (f, u) in &before {
        if !pages.contains(&(f.clone(), u.clone())) {
            match std::fs::remove_file(cdir.join(f)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => eprintln!("pica: {id}/{order}/{f}: old page not removed: {e}"),
            }
        }
    }
    let mut text = format!("title\t{}\n", title.replace(['\t', '\n'], " "));
    for (f, u) in &pages {
        text += &format!("{f}\t{u}\n");
    }
    // Fewer images than the replies count (a page that came back empty): read what came, but do
    // not keep the list, or the chapter would count as downloaded whole and never be listed again.
    if short {
        eprintln!("pica: {id}/{order}: fewer images listed than counted, not keeping the list");
        if let Err(e) = save(&cdir.join(PART), &text) {
            eprintln!("pica: {e}");
        }
    } else {
        save(&manifest, &text)?;
        let _ = std::fs::remove_file(&stale);
        let _ = std::fs::remove_file(cdir.join(PART));
    }
    Ok((title, pages))
}

/// Remove half-written downloads (`.NAME.PID.tmp`) left by kpw6 processes that are gone, e.g.
/// a background download cut off when the reader quit.
pub(crate) fn clean_stale_tmp(cdir: &Path) {
    let Ok(rd) = std::fs::read_dir(cdir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_prefix('.').and_then(|n| n.strip_suffix(".tmp")) else { continue };
        let pid = stem.rsplit('.').next().and_then(|p| p.parse::<u32>().ok());
        if pid.is_some_and(|p| p != std::process::id() && !Path::new(&format!("/proc/{p}")).exists()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// In a chapter's folder: the images of a chapter listed short (`Client::pages`), in place of a
/// pages.tsv, which only a whole list gets (a chapter with this alone is not complete).
pub(crate) const PART: &str = "pages.part.tsv";

/// Beside a chapter's pages.tsv: an image server said one of its images is gone (HTTP 404 or
/// 410), so the list is asked for again the next time the chapter opens online.
const STALE: &str = "pages.stale";

/// A chapter's image downloads: one that the server says is gone marks the chapter's list as
/// stale.
struct ChapterFetch {
    inner: Arc<dyn Fetch>,
    stale: PathBuf,
}

impl Fetch for ChapterFetch {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, String> {
        let r = self.inner.fetch(url);
        if let Err(e) = &r {
            if e.contains("HTTP 404") || e.contains("HTTP 410") {
                let _ = save(&self.stale, "");
            }
        }
        r
    }
}

pub(crate) fn remote_pages(
    dir: &Path,
    id: &str,
    order: u64,
    list: &[(String, String)],
    fetch: Arc<dyn Fetch>,
) -> Vec<Page> {
    let cdir = dir.join("cache").join(id).join(order.to_string());
    clean_stale_tmp(&cdir);
    let fetch: Arc<dyn Fetch> = Arc::new(ChapterFetch { inner: fetch, stale: cdir.join(STALE) });
    list.iter()
        .map(|(f, u)| {
            Page::Remote(Arc::new(Remote {
                name: format!("{id}/{order}/{f}"),
                url: u.clone(),
                cache: cdir.join(f),
                fetch: fetch.clone(),
            }))
        })
        .collect()
}

/// Download pages in the background, `threads` at a time, starting at `from` and wrapping
/// around, so the reader finds them cached. Detached: the process exiting ends them, and so
/// does setting the returned flag (after the page each thread is on).
pub(crate) fn background(pages: &[Page], from: usize, threads: usize) -> Arc<AtomicBool> {
    background_then(pages, from, threads, |_| {})
}

/// `background`, and when every page has been tried (and nothing stopped it), `then` on the
/// last thread to finish, with the stop flag.
pub(crate) fn background_then(
    pages: &[Page],
    from: usize,
    threads: usize,
    then: impl FnOnce(&AtomicBool) + Send + 'static,
) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let remotes: Arc<Vec<Arc<Remote>>> =
        Arc::new(pages.iter().filter_map(|p| if let Page::Remote(r) = p { Some(r.clone()) } else { None }).collect());
    let next = Arc::new(AtomicUsize::new(0));
    let threads = threads.max(1);
    let left = Arc::new(AtomicUsize::new(threads));
    let then = Arc::new(Mutex::new(Some(then)));
    for _ in 0..threads {
        let (remotes, next, stop, left, then) =
            (remotes.clone(), next.clone(), stop.clone(), left.clone(), then.clone());
        let _ = std::thread::Builder::new().name("pica-dl".into()).spawn(move || {
            loop {
                book::give_way(&stop);
                let k = next.fetch_add(1, Ordering::Relaxed);
                if k >= remotes.len() || stop.load(Ordering::Relaxed) {
                    break;
                }
                let r = &remotes[(from + k) % remotes.len()];
                if let Err(e) = r.ensure_cached() {
                    elog!("pica: {e}");
                }
            }
            if left.fetch_sub(1, Ordering::AcqRel) == 1 && !stop.load(Ordering::Relaxed) {
                if let Some(f) = then.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    f(&stop);
                }
            }
        });
    }
    stop
}

/// Get chapter `order` of comic `id` ready ahead of time: its page list and first `n` pages, so
/// turning to it from the end of the one before needs no waiting. Stops between pages when
/// `stop` is set. The first page, when it is in.
pub(crate) fn prefetch_chapter(
    dir: &Path,
    id: &str,
    order: u64,
    n: usize,
    fetch: Arc<dyn Fetch>,
    stop: &AtomicBool,
) -> Option<Page> {
    let c = client(dir, true).ok();
    let list = match chapter(c.as_ref(), dir, id, order) {
        Ok((_, list)) => list,
        Err(e) => {
            elog!("prefetch {id} chapter {order}: {e}");
            return None;
        }
    };
    let mut got = 0;
    let pages = remote_pages(dir, id, order, &list, fetch);
    for p in pages.iter().take(n) {
        book::give_way(stop);
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        if let Page::Remote(r) = p {
            match r.ensure_cached() {
                Ok(_) => got += 1,
                Err(e) => elog!("prefetch: {e}"),
            }
        }
    }
    outln!("prefetched {id} chapter {order} ({got} pages)");
    pages.into_iter().next().filter(|p| matches!(p, Page::Remote(r) if book::cached_whole(&r.cache)))
}

/// Chapters of comic `id` whose pages are all in the cache (they read offline).
pub(crate) fn complete_eps(dir: &Path, id: &str) -> HashSet<u64> {
    let cdir = dir.join("cache").join(id);
    let Ok(rd) = std::fs::read_dir(&cdir) else { return HashSet::new() };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.parse::<u64>().ok()))
        .filter(|order| {
            let edir = cdir.join(order.to_string());
            let Ok(text) = crate::atomic::read_text(&edir.join("pages.tsv")) else { return false };
            let Some(files) = text.lines().skip(1).map(page_entry).collect::<Option<Vec<_>>>() else { return false };
            !files.is_empty() && files.iter().all(|(f, _)| book::cached_whole(&edir.join(f)))
        })
        .collect()
}

/// What changes when a chapter of comic `id` on the Kindle does: how many chapter folders it
/// has, and their modified times together (each page and each page list is renamed into its
/// chapter's folder when it is written, a chapter removed goes with its folder). None: no
/// chapter of it here. Also the newest of those times (ns since 1970).
pub(crate) fn cache_stamp(dir: &Path, id: &str) -> Option<((usize, u128), u128)> {
    let rd = std::fs::read_dir(dir.join("cache").join(id)).ok()?;
    let (mut stamp, mut newest) = ((0usize, 0u128), 0u128);
    for e in rd.flatten() {
        if e.file_name().to_str().is_none_or(|n| n.parse::<u64>().is_err()) {
            continue;
        }
        let t = e.metadata().ok().and_then(|m| m.modified().ok());
        let ns = t.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
        stamp = (stamp.0 + 1, stamp.1.wrapping_add(ns.wrapping_mul(stamp.0 as u128 + 1)));
        newest = newest.max(ns);
    }
    (stamp.0 > 0).then_some((stamp, newest))
}

/// Chapters of comic `id` listed short (a `PART` list, no pages.tsv) with at least one of their
/// images here: they read offline, but are not complete.
pub(crate) fn part_eps(dir: &Path, id: &str) -> HashSet<u64> {
    let cdir = dir.join("cache").join(id);
    let Ok(rd) = std::fs::read_dir(&cdir) else { return HashSet::new() };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.parse::<u64>().ok()))
        .filter(|order| {
            let edir = cdir.join(order.to_string());
            if edir.join("pages.tsv").exists() {
                return false;
            }
            let Ok(text) = crate::atomic::read_text(&edir.join(PART)) else { return false };
            text.lines().skip(1).filter_map(page_entry).any(|(f, _)| book::cached_whole(&edir.join(f)))
        })
        .collect()
}

/// Bytes an ordinary writer may still use on the filesystem holding `path`.
pub(crate) fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs only writes the struct we pass; `c` is a valid C string.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as u64 * s.f_frsize as u64)
}

/// Whole-comic downloads stop when the Kindle's user storage (which also holds its books) has
/// less than this left.
pub(crate) const MIN_FREE: u64 = 300 << 20;

/// "820 KB", "45 MB", "1.3 GB".
pub(crate) fn human_bytes(b: u64) -> String {
    match b {
        b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
        b if b >= 10 << 20 => format!("{} MB", (b + (1 << 19)) >> 20),
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1u64 << 20) as f64),
        b => format!("{} KB", (b + 512) >> 10),
    }
}

/// Total size of the files under `p`.
pub(crate) fn dir_bytes(p: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(p) else { return 0 };
    rd.flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_bytes(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

/// A file's time as the trims order it, oldest first. A time over a day ahead of the clock
/// was set before the clock went back (a flat battery resets the Kindle's to an old date), and
/// the file has not been used since (using it sets its time to now): it counts as oldest.
pub(crate) fn used_at(t: std::time::SystemTime) -> std::time::SystemTime {
    let ahead = t.duration_since(std::time::SystemTime::now()).unwrap_or_default();
    if ahead > std::time::Duration::from_secs(86400) {
        std::time::SystemTime::UNIX_EPOCH
    } else {
        t
    }
}

/// Keep the files directly in `dir` under `max` bytes: past it, delete the oldest (by
/// modification time, `used_at`) until `to` bytes are left. Files deleted and bytes freed.
pub(crate) fn trim_dir(dir: &Path, max: u64, to: u64) -> (usize, u64) {
    let Ok(rd) = std::fs::read_dir(dir) else { return (0, 0) };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok().filter(|m| m.is_file())?;
            Some((used_at(m.modified().ok()?), m.len(), e.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= max {
        return (0, 0);
    }
    files.sort();
    let (mut n, mut freed) = (0, 0);
    for (_, len, path) in files {
        if total <= to {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            (total, n, freed) = (total - len, n + 1, freed + len);
        }
    }
    (n, freed)
}

/// In a comic's cache folder: it was downloaded on purpose (下载全部 or one chapter), so the
/// reading-cache limit leaves it alone.
pub(crate) const KEEP: &str = "keep";

/// The limits for pages read online (cache-limit.txt): stored value, label, bytes (0: none).
pub(crate) const CACHE_LIMITS: [(&str, &str, u64); 4] =
    [("1g", "1 GB", 1 << 30), ("2g", "2 GB", 2 << 30), ("500m", "500 MB", 500 << 20), ("off", "不限", 0)];

/// In a comic's cache folder: chapters of it were read online (the reader opened them), so the
/// reading-cache limit may delete them, unless KEEP is there too. A comic with neither (put there
/// some other way) is never trimmed.
pub(crate) const ONLINE: &str = "online";

/// The reading-cache limit chosen (index into CACHE_LIMITS; 1 GB unless set; 不限 when the
/// file is there but cannot be read).
pub(crate) fn cache_limit(dir: &Path) -> usize {
    match std::fs::read_to_string(dir.join("cache-limit.txt")) {
        Ok(v) => CACHE_LIMITS.iter().position(|l| l.0 == v.trim()).unwrap_or(0),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(_) => CACHE_LIMITS.len() - 1,
    }
}

/// Comic `id` was downloaded on purpose (see KEEP).
pub(crate) fn is_kept(dir: &Path, id: &str) -> bool {
    dir.join("cache").join(id).join(KEEP).exists()
}

pub(crate) fn set_cache_limit(dir: &Path, i: usize) -> Result<(), String> {
    save(&dir.join("cache-limit.txt"), &format!("{}\n", CACHE_LIMITS[i % CACHE_LIMITS.len()].0))
}

/// Comic `id` was downloaded on purpose (see KEEP).
pub(crate) fn mark_kept(dir: &Path, id: &str) {
    let cdir = dir.join("cache").join(id);
    if let Err(e) = std::fs::create_dir_all(&cdir).and_then(|_| std::fs::write(cdir.join(KEEP), b"")) {
        elog!("{}: {e}", cdir.display());
    }
}

/// Chapter `order` of comic `id` was just opened: the reading-cache limit deletes the chapters
/// opened longest ago first (the folder's time says when).
pub(crate) fn touch_chapter(dir: &Path, id: &str, order: u64) {
    let cdir = dir.join("cache").join(id);
    if let Ok(f) = std::fs::File::open(cdir.join(order.to_string())) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
    let online = cdir.join(ONLINE);
    if !online.exists() {
        let _ = std::fs::write(online, b"");
    }
}

/// Keep the chapters read online (comics marked ONLINE and not KEEP) under `max` bytes: past
/// it, delete whole chapters, opened longest ago first, until 3/4 of it is left. The chapter
/// each comic was left at stays, and so does one opened (or added to) since the scan. The
/// first time (cache/.kept-v1 missing), everything already in the cache counts as downloaded:
/// what was there before this limit existed is not touched. When something cannot be read
/// (which comic is kept, where each was left), nothing is deleted. Chapters deleted and bytes
/// freed.
pub(crate) fn trim_reading_cache(dir: &Path, max: u64) -> (usize, u64) {
    let root = dir.join("cache");
    let Ok(rd) = std::fs::read_dir(&root) else { return (0, 0) };
    let comics: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| Some((e.file_name().to_str()?.to_string(), e.path())))
        .filter(|(id, _)| id != "covers" && id != "lists")
        .collect();
    let flag = root.join(".kept-v1");
    if !flag.exists() {
        for (id, _) in &comics {
            mark_kept(dir, id);
        }
        let _ = std::fs::write(&flag, b"");
        return (0, 0);
    }
    let swept = sweep_looked_at(dir, &comics);
    if swept > 0 {
        outln!("cache: {swept} comics only looked at cleaned away");
    }
    if max == 0 {
        return (0, 0);
    }
    let left_file = dir.join("last-ep.txt");
    let journal = crate::progress::journal_of(&left_file);
    if [&left_file, &journal].iter().any(|f| f.exists() && std::fs::read(f).is_err()) {
        return (0, 0);
    }
    let left_at = last_eps(dir);
    // (When it was opened as the trim orders it, its size, its folder, its time as read.)
    let mut chapters: Vec<(std::time::SystemTime, u64, PathBuf, std::time::SystemTime)> = Vec::new();
    for (id, cdir) in &comics {
        // Only read online, surely: a marker that cannot be looked at counts as kept.
        if !matches!((cdir.join(ONLINE).try_exists(), cdir.join(KEEP).try_exists()), (Ok(true), Ok(false))) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(cdir) else { continue };
        for e in rd.flatten() {
            let Some(order) = e.file_name().to_str().and_then(|n| n.parse::<u64>().ok()) else { continue };
            if left_at.get(id) == Some(&order) {
                continue;
            }
            let Some(at) = e.metadata().ok().filter(|m| m.is_dir()).and_then(|m| m.modified().ok()) else { continue };
            chapters.push((used_at(at), dir_bytes(&e.path()), e.path(), at));
        }
    }
    let mut total: u64 = chapters.iter().map(|c| c.1).sum();
    if total <= max {
        return (0, 0);
    }
    chapters.sort();
    let (mut n, mut freed) = (0, 0);
    for (_, len, path, at) in chapters {
        if total <= max / 4 * 3 {
            break;
        }
        // Downloaded on purpose since this started (下载全部 tapped meanwhile), or opened or
        // added to since the scan: it stays.
        if path.parent().is_none_or(|c| !matches!(c.join(KEEP).try_exists(), Ok(false))) {
            continue;
        }
        if std::fs::symlink_metadata(&path).and_then(|m| m.modified()).ok() != Some(at) {
            continue;
        }
        if std::fs::remove_dir_all(&path).is_ok() {
            (total, n, freed) = (total - len, n + 1, freed + len);
        }
    }
    (n, freed)
}

/// How long the folder of a comic only looked at stays (it may still be on screen meanwhile).
const LOOKED_AT_KEPT: std::time::Duration = std::time::Duration::from_secs(3600);

/// Comics only opened to their details online (comic.json and eps.tsv saved, no chapter read,
/// not downloaded, not waiting in downloads.tsv), unchanged for `LOOKED_AT_KEPT` (or since before
/// the clock went back, `used_at`): their folders
/// go, or every comic ever looked at would stay on the Kindle for good (and show in 已下载). One
/// that cannot be looked at surely stays. How many went.
fn sweep_looked_at(dir: &Path, comics: &[(String, PathBuf)]) -> usize {
    let queued = crate::atomic::read_text(&dir.join(DOWNLOADS)).unwrap_or_default();
    let queued: HashSet<&str> = queued.lines().filter_map(|l| l.split('\t').next()).collect();
    let Some(old) = std::time::SystemTime::now().checked_sub(LOOKED_AT_KEPT) else { return 0 };
    let mut n = 0;
    for (id, cdir) in comics {
        if queued.contains(id.as_str()) || !matches!(cdir.join(KEEP).try_exists(), Ok(false)) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(cdir) else { continue };
        let mut times = vec![std::fs::metadata(cdir).and_then(|m| m.modified()).ok()];
        let mut only_details = true;
        for e in rd {
            let Ok(e) = e else {
                only_details = false;
                break;
            };
            let name = e.file_name();
            if !matches!(name.to_str(), Some("comic.json" | "eps.tsv")) {
                only_details = false;
                break;
            }
            times.push(e.metadata().and_then(|m| m.modified()).ok());
        }
        if only_details
            && times.iter().all(|t| t.is_some_and(|t| used_at(t) < old))
            && std::fs::remove_dir_all(cdir).is_ok()
        {
            n += 1;
        }
    }
    n
}

/// The cover thumbnails kept on disk: at most 48 MB (about 1500 covers), trimmed to 32 MB.
pub(crate) const COVERS_MAX: u64 = 48 << 20;
pub(crate) const COVERS_TO: u64 = 32 << 20;

/// A comic with something in the cache.
pub(crate) struct Cached {
    /// From the saved details (comic.json); just the id when there are none.
    pub comic: Comic,
    /// Chapters it has (eps.tsv), and how many of them are complete in the cache.
    pub eps: usize,
    pub done: usize,
    pub bytes: u64,
    /// Last change: a chapter or page added.
    pub at: std::time::SystemTime,
    /// Downloaded on purpose (not only pages read online, which the cache limit may delete).
    pub kept: bool,
    /// Chapter folders in it (none: only its details, saved when it was looked at).
    pub chapters: usize,
}

/// The comics in the cache, most recently changed first.
pub(crate) fn cached(dir: &Path) -> Vec<Cached> {
    let root = dir.join("cache");
    let Ok(rd) = std::fs::read_dir(&root) else { return Vec::new() };
    let mut out: Vec<Cached> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let id = e.file_name().to_str()?.to_string();
            let cdir = e.path();
            let comic = crate::atomic::read_text(&cdir.join("comic.json"))
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .map(|v| pica::comic_from(&v))
                .filter(|c| !c.title.is_empty())
                .unwrap_or_else(|| Comic { id: id.clone(), title: id.clone(), ..Comic::default() });
            let chapters: Vec<PathBuf> = std::fs::read_dir(&cdir)
                .ok()?
                .flatten()
                .filter(|c| c.file_name().to_str().is_some_and(|n| n.parse::<u64>().is_ok()))
                .map(|c| c.path())
                .collect();
            // Not a comic (covers, saved lists): no chapters, details or chapter list in it.
            if chapters.is_empty() && !cdir.join("comic.json").is_file() && !cdir.join("eps.tsv").is_file() {
                return None;
            }
            let listed = crate::atomic::read_text(&cdir.join("eps.tsv")).map(|t| t.lines().count()).unwrap_or(0);
            // (A time from before the clock went back counts as long ago: `used_at`.)
            let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok().map(used_at);
            let at = chapters.iter().filter_map(|p| mtime(p)).chain(mtime(&cdir)).max()?;
            Some(Cached {
                comic: Comic { id: id.clone(), ..comic },
                eps: listed.max(chapters.len()),
                done: complete_eps(dir, &id).len(),
                bytes: dir_bytes(&cdir),
                at,
                kept: cdir.join(KEEP).exists(),
                chapters: chapters.len(),
            })
        })
        .collect();
    out.sort_by_key(|e| std::cmp::Reverse(e.at));
    out
}

/// Delete everything cached for comic `id` (its pages and saved details).
pub(crate) fn remove_cached(dir: &Path, id: &str) -> Result<(), String> {
    if id.is_empty() || id.contains(['/', '.']) {
        return Err(format!("不是漫画 id：{id}"));
    }
    let cdir = dir.join("cache").join(id);
    std::fs::remove_dir_all(&cdir).map_err(|e| format!("{}: {e}", cdir.display()))
}

fn cache_cmd(dir: &Path, rest: &[String]) -> Result<(), String> {
    if let [rm, id] = rest {
        if rm == "rm" {
            // Still in the app's downloads (running or waiting, also with the app closed: it
            // resumes them at its next start): deleted here it would only be downloaded again,
            // whole, behind the reader's back. The app's own delete stops the download first.
            if load_downloads(dir).iter().any(|(d, _)| d == id) {
                return Err(format!("{id} 还在 App 的下载里（正在下或等着下）：请在 App 的「已下载」里删除它"));
            }
            remove_cached(dir, id)?;
            outln!("已删除 {id} 的缓存");
            return Ok(());
        }
    }
    if !rest.is_empty() {
        return Err("用法：kpw6 pica cache [rm 漫画id]".into());
    }
    let all = cached(dir);
    for c in &all {
        outln!(
            "{}  {:>8}  完整 {}/{} 话  {}  {}",
            c.comic.id,
            human_bytes(c.bytes),
            c.done,
            c.eps,
            if c.kept { "下载的" } else { "读过的" },
            c.comic.title
        );
    }
    let total: u64 = all.iter().map(|c| c.bytes).sum();
    let free = free_bytes(dir).map(human_bytes).unwrap_or_else(|| "?".into());
    let covers = dir_bytes(&dir.join("cache").join("covers"));
    outln!(
        "共 {} 本，{}（另有封面缓存 {}，上限 {}）；剩余空间 {free}",
        all.len(),
        human_bytes(total),
        human_bytes(covers),
        human_bytes(COVERS_MAX)
    );
    let read: u64 = all.iter().filter(|c| !c.kept).map(|c| c.bytes).sum();
    outln!("读过的（不是下载的）{}，上限 {}", human_bytes(read), CACHE_LIMITS[cache_limit(dir)].1);
    outln!("7z 漫画解出来的图片 {}，上限同上", human_bytes(dir_bytes(&crate::sevenz::root_in(dir))));
    Ok(())
}

/// How a whole-comic download sees the Kindle's Wi-Fi: whether it is down, how long to wait for
/// it, how often to look (tests use their own).
#[derive(Clone)]
pub(crate) struct Wifi {
    pub down: Arc<dyn Fn() -> bool + Send + Sync>,
    pub wait: std::time::Duration,
    pub poll: std::time::Duration,
}

impl Default for Wifi {
    fn default() -> Self {
        Wifi {
            down: Arc::new(pica::wifi_down),
            wait: std::time::Duration::from_secs(600),
            poll: std::time::Duration::from_secs(2),
        }
    }
}

/// The downloads under way (the running one first, then the queue): "id TAB 1,2,3" a line,
/// written as they change, so an exit or a crash in the middle goes on at the next start.
const DOWNLOADS: &str = "downloads.tsv";

pub(crate) fn downloads_text(list: &[(&str, &[u64])]) -> String {
    list.iter()
        .map(|(id, orders)| format!("{id}\t{}\n", orders.iter().map(u64::to_string).collect::<Vec<_>>().join(",")))
        .collect()
}

/// Write the downloads under way (text from downloads_text); none: the file goes.
pub(crate) fn save_downloads(dir: &Path, text: &str) {
    let p = dir.join(DOWNLOADS);
    let r = if text.is_empty() {
        std::fs::remove_file(&p).or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(e.to_string())
            }
        })
    } else {
        save(&p, text)
    };
    if let Err(e) = r {
        elog!("{DOWNLOADS}: {e}");
    }
}

/// eps.tsv's text: "order TAB title" a chapter.
pub(crate) fn eps_text(eps: &[pica::Ep]) -> String {
    eps.iter().map(|e| format!("{}\t{}\n", e.order, e.title.replace(['\t', '\n'], " "))).collect()
}

/// A comic downloaded without ever being opened online (from 追更, or `kpw6 pica get`) has no
/// details or chapter list saved: they are saved as its download starts, so it opens offline
/// under its title. What fails is logged and the download goes on.
fn save_missing_details(c: &Client, dir: &Path, id: &str) {
    let cdir = dir.join("cache").join(id);
    if !cdir.join("comic.json").is_file() {
        match c.comic(id) {
            Ok((_, raw)) => {
                if let Err(e) = save(&cdir.join("comic.json"), &raw.to_string()) {
                    elog!("{e}");
                }
            }
            Err(e) => elog!("download {id}: details not saved: {e}"),
        }
    }
    if !cdir.join("eps.tsv").is_file() {
        match c.eps(id) {
            Ok(eps) if !eps.is_empty() => {
                if let Err(e) = save(&cdir.join("eps.tsv"), &eps_text(&eps)) {
                    elog!("{e}");
                }
            }
            Ok(_) => {}
            Err(e) => elog!("download {id}: chapter list not saved: {e}"),
        }
    }
}

/// The downloads left under way last time, with the chapters already complete taken out
/// (comics with none left are dropped). A comic on two lines (a chapter asked for while its
/// comic was downloading waits in the queue on its own) is one download, its first line's place.
pub(crate) fn load_downloads(dir: &Path) -> Vec<(String, Vec<u64>)> {
    let text = crate::atomic::read_text(&dir.join(DOWNLOADS)).unwrap_or_default();
    let mut out: Vec<(String, Vec<u64>)> = Vec::new();
    for line in text.lines() {
        let Some((id, orders)) = line.split_once('\t') else { continue };
        if id.len() != 24 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let k = match out.iter().position(|o| o.0 == id) {
            Some(k) => k,
            None => {
                out.push((id.to_string(), Vec::new()));
                out.len() - 1
            }
        };
        let done = complete_eps(dir, id);
        for o in orders.split(',').filter_map(parse_ep) {
            if !done.contains(&o) && !out[k].1.contains(&o) {
                out[k].1.push(o);
            }
        }
    }
    out.retain(|o| !o.1.is_empty());
    out
}

/// While the Kindle's Wi-Fi is down, wait (looking every `wifi.poll`) for it, or for `stop`.
/// False: still down after `wifi.wait`.
fn wait_for_wifi(stop: &AtomicBool, wifi: &Wifi) -> bool {
    let t0 = std::time::Instant::now();
    let mut said = false;
    while (wifi.down)() && !stop.load(Ordering::Relaxed) {
        if t0.elapsed() >= wifi.wait {
            return false;
        }
        if !said {
            outln!("download waiting for Wi-Fi");
            said = true;
        }
        std::thread::sleep(wifi.poll);
    }
    true
}

/// How a whole-comic download is going.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DlStatus {
    pub eps_total: usize,
    /// Chapters finished (all pages there) and chapters that failed.
    pub eps_done: usize,
    pub eps_failed: usize,
    pub pages: usize,
    pub finished: bool,
    /// Stopped because the Kindle's storage ran low (MIN_FREE).
    pub low_space: bool,
    /// Stopped because the server turned the login down (expired): every chapter left would
    /// fail the same way, so they wait for a new login instead.
    pub logged_out: bool,
    /// Stopped because the Kindle's Wi-Fi stayed down for the whole wait (`Wifi::wait`): the
    /// chapters left are not failed; they wait for Wi-Fi.
    pub no_wifi: bool,
    /// Stopped because pages could not be written (`cannot_write`: the storage full, gone
    /// read-only or failing): the chapters left are not failed; they wait, as for low space.
    pub no_write: bool,
}

/// Download chapters `orders` of comic `id` in the background, 2 pages at a time, one chapter
/// after another, so they read offline. Setting `stop` ends it after the pages in flight.
pub(crate) struct Download {
    pub id: String,
    /// The chapters it was asked for.
    pub orders: Vec<u64>,
    pub status: Arc<Mutex<DlStatus>>,
    pub stop: Arc<AtomicBool>,
}

impl Download {
    /// As start_with, seeing the Kindle's own Wi-Fi (the app passes its own `Wifi`).
    #[cfg(test)]
    pub fn start(dir: &Path, id: &str, orders: Vec<u64>) -> Result<Download, String> {
        Download::start_with(dir, id, orders, Wifi::default())
    }

    pub fn start_with(dir: &Path, id: &str, orders: Vec<u64>, wifi: Wifi) -> Result<Download, String> {
        let c = client(dir, true)?;
        mark_kept(dir, id);
        let fetch: Arc<dyn Fetch> = Arc::new(Images(client(dir, true)?));
        let status = Arc::new(Mutex::new(DlStatus { eps_total: orders.len(), ..Default::default() }));
        let stop = Arc::new(AtomicBool::new(false));
        let (st, sp, dir, idc, asked) =
            (status.clone(), stop.clone(), dir.to_path_buf(), id.to_string(), orders.clone());
        std::thread::Builder::new()
            .name("pica-get".into())
            .spawn(move || {
                let bump = |f: &dyn Fn(&mut DlStatus)| f(&mut st.lock().unwrap_or_else(|e| e.into_inner()));
                // The chapter put back once for a Wi-Fi drop (each gets one more try).
                let mut retried: Option<u64> = None;
                let mut todo: VecDeque<u64> = orders.into();
                save_missing_details(&c, &dir, &idc);
                // Chapters that failed: once more at the end (the image servers have bad
                // moments); a second failure stays counted.
                let (mut failed_eps, mut again) = (Vec::new(), false);
                loop {
                    let order = match todo.pop_front() {
                        Some(o) => o,
                        None if !again && !failed_eps.is_empty() && !sp.load(Ordering::Relaxed) => {
                            outln!("download {idc}: {} chapters failed, once more", failed_eps.len());
                            again = true;
                            todo.extend(failed_eps.drain(..));
                            continue;
                        }
                        None => break,
                    };
                    if sp.load(Ordering::Relaxed) {
                        break;
                    }
                    // Wi-Fi off (calls fail at once now, with no retries): wait for it to come
                    // back rather than failing every chapter left; off for 10 minutes: the
                    // download ends, and what it did not get waits for Wi-Fi (in the app's queue).
                    if !wait_for_wifi(&sp, &wifi) {
                        elog!("download {idc}: no Wi-Fi for {} s, stopping", wifi.wait.as_secs());
                        bump(&|s| s.no_wifi = true);
                        break;
                    }
                    if sp.load(Ordering::Relaxed) {
                        break;
                    }
                    if free_bytes(&dir).is_some_and(|f| f < MIN_FREE) {
                        elog!("download {idc}: less than {} free, stopping", human_bytes(MIN_FREE));
                        bump(&|s| s.low_space = true);
                        break;
                    }
                    let list = match chapter(Some(&c), &dir, &idc, order) {
                        Ok((_, list)) => list,
                        Err(e) if e.contains(pica::LOGGED_OUT) => {
                            elog!("download {idc} chapter {order}: {e}; stopping until a new login");
                            bump(&|s| s.logged_out = true);
                            break;
                        }
                        Err(e) if cannot_write(&e) => {
                            elog!("download {idc} chapter {order}: {e}; stopping, the storage takes no writes");
                            bump(&|s| s.no_write = true);
                            break;
                        }
                        Err(e) => {
                            elog!("download {idc} chapter {order}: {e}");
                            // Wi-Fi went while asking: once more when it is back.
                            if (wifi.down)() && retried != Some(order) {
                                retried = Some(order);
                                todo.push_front(order);
                                continue;
                            }
                            if !again {
                                failed_eps.push(order);
                                bump(&|s| s.eps_failed += 1);
                            }
                            continue;
                        }
                    };
                    let pages = remote_pages(&dir, &idc, order, &list, fetch.clone());
                    // A chapter tried before (put back for Wi-Fi, or the end-of-download pass): the
                    // pages that came then are counted already.
                    let tried = again || retried == Some(order);
                    let (next, errs, no_write) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicBool::new(false));
                    std::thread::scope(|s| {
                        for _ in 0..2 {
                            s.spawn(|| loop {
                                book::give_way(&sp);
                                if sp.load(Ordering::Relaxed) || no_write.load(Ordering::Relaxed) {
                                    return;
                                }
                                let Some(Page::Remote(r)) = pages.get(next.fetch_add(1, Ordering::Relaxed)) else {
                                    return;
                                };
                                match r.ensure_whole() {
                                    Ok(got) if !tried || got.is_some() => bump(&|s| s.pages += 1),
                                    Ok(_) => {}
                                    Err(e) => {
                                        elog!("download: {e}");
                                        if cannot_write(&e) {
                                            no_write.store(true, Ordering::Relaxed);
                                        }
                                        errs.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            });
                        }
                    });
                    if sp.load(Ordering::Relaxed) {
                        break;
                    }
                    if no_write.into_inner() {
                        elog!("download {idc} chapter {order}: stopping, the storage takes no writes");
                        bump(&|s| s.no_write = true);
                        break;
                    }
                    // A chapter listed short (an image the server could not give a place for)
                    // is not done: its list was not kept, and the end pass asks for it again.
                    let short = !dir.join("cache").join(&idc).join(order.to_string()).join("pages.tsv").exists();
                    if short {
                        elog!("download {idc} chapter {order}: images missing from its list");
                    }
                    let failed = errs.into_inner() > 0 || short;
                    // Wi-Fi went during it: the missing pages once more when it is back.
                    if failed && (wifi.down)() && retried != Some(order) {
                        retried = Some(order);
                        todo.push_front(order);
                        continue;
                    }
                    match (failed, again) {
                        (true, false) => {
                            failed_eps.push(order);
                            bump(&|s| s.eps_failed += 1);
                        }
                        (true, true) => {}
                        (false, false) => bump(&|s| s.eps_done += 1),
                        (false, true) => bump(&|s| {
                            s.eps_done += 1;
                            s.eps_failed -= 1;
                        }),
                    }
                }
                bump(&|s| s.finished = true);
            })
            .map_err(|e| e.to_string())?;
        Ok(Download { id: id.to_string(), orders: asked, status, stop })
    }

    pub fn status(&self) -> DlStatus {
        self.status.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

fn parse_ep(arg: &str) -> Option<u64> {
    arg.parse().ok().filter(|&n| n >= 1)
}

fn read(dir: &Path, rest: &[String], sim: bool) -> Result<(), String> {
    let id = resolve_comic(dir, rest.first().ok_or("用法：kpw6 pica read 漫画 [话]")?)?;
    let mut rest = &rest[1..];
    let explicit = rest.first().and_then(|a| parse_ep(a));
    if explicit.is_some() {
        rest = &rest[1..];
    }
    let order = explicit.or_else(|| last_ep(dir, &id)).unwrap_or(1);
    // Offline when the chapter was fully fetched before and there is no token.
    let c = client(dir, false)?;
    let (title, list) = chapter(c.logged_in().then_some(&c), dir, &id, order).map_err(|e| {
        if c.logged_in() {
            e
        } else {
            format!("{e}；{}", Error::Auth("没有保存的令牌".into()))
        }
    })?;
    outln!("第 {order} 话 {title}，{} 页", list.len());
    let fetch: Arc<dyn Fetch> = Arc::new(Images(c));
    let pages = remote_pages(dir, &id, order, &list, fetch);

    let mut o = crate::parse(rest)?;
    o.files = vec![format!("pica:{id}:{order}")];
    o.pages = pages;
    if !rest.iter().any(|a| a == "--secs") {
        o.secs = 900;
    }
    if sim && o.state.is_none() {
        o.state = Some(dir.join("sim-progress.txt").to_string_lossy().into_owned());
    }
    // Start the background downloads where the reader will open the chapter.
    let state = o.state.clone().unwrap_or_else(|| crate::DEFAULT_STATE.into());
    let names: Vec<String> = o.pages.iter().map(Page::name).collect();
    let from = if o.from_start {
        0
    } else {
        Progress::new(Path::new(&state), &o.files)
            .load()
            .and_then(|s| crate::progress::resolve(&s, &names))
            .map_or(0, |p| p.0)
    };
    let _ = background(&o.pages, from, 2);
    // Not worth refusing the chapter over: a full Kindle still reads what is cached.
    if let Err(e) = last_ep_store(dir, &id).save(order as usize, 0, &title) {
        elog!("last chapter not saved: {e}");
    }
    if sim {
        crate::cmd_sim(&o)
    } else {
        crate::cmd_flip(&o)
    }
}

fn get(dir: &Path, rest: &[String]) -> Result<(), String> {
    get_with(dir, rest, MIN_FREE)
}

/// Whether a page's error is the disk being full (ENOSPC: "No space left on device").
fn disk_full(e: &str) -> bool {
    e.contains("(os error 28)")
}

/// A write error that every page after it would meet too: the storage is full (28), read-only
/// (30: after a filesystem error, or lent to a computer over USB), failing (5) or over quota
/// (122). Not a network error, so asking again does not help.
pub(crate) fn cannot_write(e: &str) -> bool {
    ["(os error 28)", "(os error 30)", "(os error 5)", "(os error 122)"].iter().any(|c| e.contains(c))
}

/// What to do when the Kindle fills up: running again alone would fail the same way.
fn full_hint(dir: &Path) -> String {
    let left = free_bytes(dir).map(|f| format!("（只剩 {}）", human_bytes(f))).unwrap_or_default();
    format!("Kindle 剩余空间不足{left}：先删掉一些缓存（kpw6 pica cache 看大小，cache rm 漫画 删一本），再运行一次补下")
}

/// `get`, stopping (as the app's downloads do) once less than `min_free` is left.
fn get_with(dir: &Path, rest: &[String], min_free: u64) -> Result<(), String> {
    let id = resolve_comic(dir, rest.first().ok_or("用法：kpw6 pica get 漫画 [话|A-B|all]")?)?;
    let c = client(dir, true)?;
    let which = rest.get(1).map(String::as_str).unwrap_or("all");
    let orders: Vec<u64> = if which == "all" {
        c.eps(&id)?.iter().map(|e| e.order).collect()
    } else if let Some((a, b)) = which.split_once('-') {
        let (a, b) = (parse_ep(a).ok_or("话号要是正整数")?, parse_ep(b).ok_or("话号要是正整数")?);
        (a.min(b)..=a.max(b)).collect()
    } else {
        vec![parse_ep(which).ok_or("话号要是正整数、A-B 或 all")?]
    };
    let net = load_net(dir);
    let token = std::fs::read_to_string(dir.join("token")).ok().map(|t| t.trim().to_string());
    let fetch: Arc<dyn Fetch> = Arc::new(Images(Client::new(net, token)?));
    // Downloaded on purpose, like 下载全部: the reading-cache limit leaves it.
    mark_kept(dir, &id);
    let mut full = false;
    // Chapters that failed or came short (an image listed without media): once more at the end,
    // as the app's downloads do.
    let (mut todo, mut retry, mut again): (std::collections::VecDeque<u64>, Vec<u64>, bool) =
        (orders.iter().copied().collect(), Vec::new(), false);
    loop {
        let order = match todo.pop_front() {
            Some(o) => o,
            None if !again && !retry.is_empty() && !full => {
                outln!("{} 话没有下载完整，再试一次", retry.len());
                again = true;
                todo.extend(retry.drain(..));
                continue;
            }
            None => break,
        };
        // Full (before the chapter, or a page found it full): the chapters left would only
        // fail page by page, each a download for nothing.
        if full || free_bytes(dir).is_some_and(|f| f < min_free) {
            full = true;
            break;
        }
        let (title, list) = match chapter(Some(&c), dir, &id, order) {
            Ok(x) => x,
            Err(e) => {
                outln!("第 {order} 话：{e}");
                retry.push(order);
                continue;
            }
        };
        let pages = remote_pages(dir, &id, order, &list, fetch.clone());
        let next = AtomicUsize::new(0);
        let (done, errs, no_room) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicBool::new(false));
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| loop {
                    let k = next.fetch_add(1, Ordering::Relaxed);
                    let Some(Page::Remote(r)) = pages.get(k) else { return };
                    match r.ensure_whole() {
                        Ok(_) => done.fetch_add(1, Ordering::Relaxed),
                        Err(e) => {
                            elog!("  {e}");
                            if disk_full(&e) {
                                no_room.store(true, Ordering::Relaxed);
                            }
                            errs.fetch_add(1, Ordering::Relaxed)
                        }
                    };
                });
            }
        });
        let (d, e) = (done.into_inner(), errs.into_inner());
        full = no_room.into_inner();
        // Listed short: its list was not kept, so it is not complete.
        let short = !dir.join("cache").join(&id).join(order.to_string()).join("pages.tsv").exists();
        if e > 0 || short {
            retry.push(order);
        }
        let again = if full { "" } else { "（再运行一次会补下）" };
        outln!(
            "第 {order} 话 {title}：{d}/{} 页{}{}",
            list.len(),
            if e > 0 { format!("，{e} 页失败{again}") } else { String::new() },
            if short { "，服务器少给了图片" } else { "" }
        );
    }
    if full {
        outln!("{}", full_hint(dir));
    }
    let complete = complete_eps(dir, &id);
    let failed = orders.iter().filter(|o| !complete.contains(o)).count();
    outln!("缓存目录：{}", dir.join("cache").join(&id).display());
    if full {
        Err(format!("空间不足，{failed} 话没有下载完整"))
    } else if failed > 0 {
        Err(format!("{failed} 话没有下载完整"))
    } else {
        Ok(())
    }
}

fn net(dir: &Path, rest: &[String]) -> Result<(), String> {
    if !rest.is_empty() {
        let mut n = load_net_file(dir);
        for kv in rest {
            let (k, v) = kv.split_once('=').ok_or(format!("要写成 键=值，不是 {kv}"))?;
            set_net(&mut n, k, v)?;
        }
        if n.ip.is_some() && n.proxy.is_some() {
            return Err("ip（分流）和 proxy 只能用一个：把另一个设成 off".into());
        }
        save(&dir.join("net.conf"), &net_text(&n))?;
        out!("已保存：\n{}", net_text(&n));
        return Ok(());
    }
    for b in net_problems(dir) {
        outln!("{b}（跳过）");
    }
    out!("当前设置：\n{}", net_text(&load_net(dir)));
    let c = client(dir, false)?;
    match c.probe() {
        Ok(m) => outln!("API：{m}"),
        Err(e) => outln!("API：失败 —— {e}\n  可以试试 kpw6 pica net ip=1（或 ip=2），或者设置 proxy"),
    }
    for h in ["storage-b.picacomic.com", "s3.picacomic.com"] {
        match c.probe_image_host(h) {
            Ok(code) => outln!("图片服务器 {h}：可达（HTTP {code}）"),
            Err(e) => outln!("图片服务器 {h}：失败 —— {e}"),
        }
    }
    if c.logged_in() {
        match c.profile() {
            Ok(_) => outln!("登录：有效"),
            Err(e) => outln!("登录：{e}"),
        }
    } else {
        outln!("登录：还没有（kpw6 pica login 邮箱）");
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    #[test]
    fn shape_has_no_values() {
        let v = serde_json::json!({"comics": [{"title": "秘密", "n": 3, "ok": true, "t": {"p": "x"}}, {}], "empty": [], "none": null});
        let s = shape(&v, 0);
        assert_eq!(s, "{comics: [2×{n: num, ok: bool, t: {p: str}, title: str}], empty: [0×-], none: null}");
        assert!(!s.contains("秘密"));
    }

    /// A tiny fake PicACG on 127.0.0.1: checks every API signature like the real server would
    /// (answering a bad one with an empty "success"), serves one comic with 2 chapters of 3
    /// pages, and counts image downloads.
    pub(crate) struct Fake {
        pub(crate) api: String,
        pub(crate) image_hits: Arc<Mutex<Vec<String>>>,
        /// While set, every API call gets an error back (the list cannot be had: as offline).
        pub(crate) down: Arc<std::sync::atomic::AtomicBool>,
    }

    /// A local pica server: sign-in (me@example.com / pw gives TOKEN123), profile, one comic.
    pub(crate) fn fake() -> Fake {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let image_hits = Arc::new(Mutex::new(Vec::new()));
        let (hits, server) = (image_hits.clone(), base.clone());
        // 我的收藏: 45 comics, newest added first; 收藏 switches one in or out.
        let favs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new((1..=45).map(|i| format!("f{i:023x}")).collect()));
        let down = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let is_down = down.clone();
        // 随机本子: each ask a new batch of 20.
        let batches = Arc::new(AtomicUsize::new(0));
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let (hits, server, favs, is_down, batches) =
                    (hits.clone(), server.clone(), favs.clone(), is_down.clone(), batches.clone());
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let head_end = loop {
                        let n = s.read(&mut tmp).unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let mut lines = head.lines();
                    let req: Vec<&str> = lines.next().unwrap().split(' ').collect();
                    let (method, path) = (req[0], req[1].trim_start_matches('/'));
                    let hdr: std::collections::HashMap<String, String> = lines
                        .filter_map(|l| l.split_once(':'))
                        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                        .collect();
                    let len: usize = hdr.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
                    while buf.len() < head_end + len {
                        let n = s.read(&mut tmp).unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
                    // Pictures that come slowly: half then silence (stall-), steadily in tenths
                    // a tenth of a second apart (trickle-), or a byte now and then for ever
                    // (endless-, as long as the client listens).
                    if let Some(img) = path
                        .strip_prefix("static/")
                        .filter(|i| ["stall", "trickle", "endless"].iter().any(|k| i.starts_with(k)))
                    {
                        hits.lock().unwrap().push(img.to_string());
                        let data = include_bytes!("../testdata/jpeg/huff.jpg");
                        let len = if img.starts_with("endless") { 10 << 20 } else { data.len() };
                        let head = format!(
                            "HTTP/1.1 200 X\r\nContent-Type: image/jpeg\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                        );
                        let pause = |ms| std::thread::sleep(std::time::Duration::from_millis(ms));
                        let _ = s.write_all(head.as_bytes());
                        if img.starts_with("stall") {
                            let _ = s.write_all(&data[..data.len() / 2]);
                            pause(3000);
                        } else if img.starts_with("trickle") {
                            for c in data.chunks(data.len().div_ceil(10)) {
                                pause(100);
                                if s.write_all(c).is_err() {
                                    return;
                                }
                            }
                        } else {
                            for b in data.iter().cycle().take(300) {
                                pause(100);
                                if s.write_all(&[*b]).is_err() {
                                    return;
                                }
                            }
                        }
                        return;
                    }
                    let (status, ctype, out): (u16, &str, Vec<u8>) = if is_down.load(Ordering::SeqCst)
                        && !path.starts_with("static/")
                    {
                        (400, "application/json", br#"{"code":400,"error":"1000","message":"down"}"#.to_vec())
                    } else if let Some(img) = path.strip_prefix("static/") {
                        let seen = {
                            let mut h = hits.lock().unwrap();
                            h.push(img.to_string());
                            h.iter().filter(|x| *x == img).count()
                        };
                        if img.starts_with("missing") {
                            (404, "text/plain", b"no".to_vec())
                        } else if img.starts_with("errpage") || (img.starts_with("errfirst") && seen == 1) {
                            // A proxy's or a CDN's error page sent as a success.
                            (200, "text/html", b"\n<!DOCTYPE html><html><body>502 Bad Gateway</body></html>".to_vec())
                        } else if img.starts_with("flaky") && seen == 1 {
                            // A bad moment: the first time only.
                            (503, "text/plain", b"busy".to_vec())
                        } else if img.starts_with("shortalways") || (img.starts_with("shortfirst") && seen == 1) {
                            // A JPEG with its data ending early (end marker still there).
                            (200, "image/jpeg", tests::short_jpeg())
                        } else if img.starts_with("shortfirst") {
                            (200, "image/jpeg", include_bytes!("../testdata/jpeg/huff.jpg").to_vec())
                        } else if img.starts_with("cover-") {
                            (200, "image/png", tests::cover_png())
                        } else {
                            (200, "image/jpeg", format!("IMG:{img}").into_bytes())
                        }
                    } else {
                        let g = |k: &str| hdr.get(k).cloned().unwrap_or_default();
                        let ok_sig = pica::sign(path, &g("time"), &g("nonce"), method) == g("signature")
                            && g("api-key") == "C69BAF41DA5ABD1FFEDC6D2FEA56B";
                        let authed = g("authorization") == "TOKEN123";
                        let j = |v: serde_json::Value| (200, "application/json", v.to_string().into_bytes());
                        if !ok_sig {
                            j(serde_json::json!({ "code": 200, "message": "success" }))
                        } else if path == "auth/sign-in" {
                            let b: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                            if b["email"] == "me@example.com" && b["password"] == "pw" {
                                j(
                                    serde_json::json!({ "code": 200, "message": "success", "data": { "token": "TOKEN123" } }),
                                )
                            } else {
                                (
                                    400,
                                    "application/json",
                                    br#"{"code":400,"error":"1004","message":"invalid email or password"}"#.to_vec(),
                                )
                            }
                        } else if !authed {
                            (
                                401,
                                "application/json",
                                br#"{"code":401,"error":"1005","message":"unauthorized"}"#.to_vec(),
                            )
                        } else if let Some(rest) = path.strip_prefix("comics/aaaaaaaaaaaaaaaaaaaaaaaa/order/") {
                            let order: u64 = rest.split('/').next().unwrap().parse().unwrap();
                            let page: u64 = rest.rsplit('=').next().unwrap().parse().unwrap();
                            // 3 images over 2 response pages (limit 2).
                            let docs: Vec<serde_json::Value> = (0..3u64)
                                .skip(((page - 1) * 2) as usize)
                                .take(2)
                                .map(|i| serde_json::json!({ "media": { "originalName": format!("p{i}.JPG"), "path": format!("tobeimg/c{order}p{i}.jpg"), "fileServer": server } }))
                                .collect();
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "pages": { "docs": docs, "total": 3, "limit": 2, "page": page, "pages": 2 }, "ep": { "title": format!("Chapter {order}") } } }),
                            )
                        } else if path.starts_with("comics/dddddddddddddddddddddddd/order/") {
                            // A hostile page list: a path with a line break and a tab in it,
                            // which would forge a pages.tsv line pointing outside the cache.
                            let evil = format!("x.jpg\n../../../escaped.jpg\t{server}/static/evil");
                            let docs = serde_json::json!([
                                { "media": { "originalName": "d1.jpg", "path": "d1.jpg", "fileServer": server } },
                                { "media": { "originalName": "x.jpg", "path": evil, "fileServer": server } },
                            ]);
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "pages": { "docs": docs, "total": 2, "limit": 40, "page": 1, "pages": 1 }, "ep": { "title": "D" } } }),
                            )
                        } else if path.starts_with(&format!("comics/{}/order/", "6".repeat(24))) {
                            // 3 images; the first time it is asked, the second comes without
                            // its media (a server fault that passes).
                            static ASKED: AtomicUsize = AtomicUsize::new(0);
                            let first = ASKED.fetch_add(1, Ordering::SeqCst) == 0;
                            let docs: Vec<serde_json::Value> = (0..3u64)
                                .map(|i| if first && i == 1 { serde_json::json!({ "media": null }) } else {
                                    serde_json::json!({ "media": { "originalName": format!("s{i}.jpg"), "path": format!("s{i}.jpg"), "fileServer": server } })
                                })
                                .collect();
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "pages": { "docs": docs, "total": 3, "limit": 40, "page": 1, "pages": 1 }, "ep": { "title": "Six" } } }),
                            )
                        } else if let Some(c) = ['4', '3']
                            .into_iter()
                            .find(|c| path.starts_with(&format!("comics/{}/order/", c.to_string().repeat(24))))
                        {
                            // As "6…" (for `get`): "4…" lists its second image without media the
                            // first time, "3…" every time.
                            static ASKED: AtomicUsize = AtomicUsize::new(0);
                            let short = c == '3' || ASKED.fetch_add(1, Ordering::SeqCst) == 0;
                            let docs: Vec<serde_json::Value> = (0..3u64)
                                .map(|i| if short && i == 1 { serde_json::json!({ "media": null }) } else {
                                    serde_json::json!({ "media": { "originalName": format!("g{i}.jpg"), "path": format!("g{c}{i}.jpg"), "fileServer": server } })
                                })
                                .collect();
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "pages": { "docs": docs, "total": 3, "limit": 40, "page": 1, "pages": 1 }, "ep": { "title": "Get" } } }),
                            )
                        } else if path.starts_with("comics/eeeeeeeeeeeeeeeeeeeeeeee/order/") {
                            // A chapter the server lists with no pages at all.
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "pages": { "docs": [], "total": 0, "limit": 40, "page": 1, "pages": 1 }, "ep": { "title": "E" } } }),
                            )
                        } else if path.starts_with("comics/bbbbbbbbbbbbbbbbbbbbbbbb/order/99/") {
                            // A chapter taken down since it was asked for: the server says so.
                            (
                                400,
                                "application/json",
                                br#"{"code":400,"error":"1014","message":"ep not found"}"#.to_vec(),
                            )
                        } else if let Some(rest) = path.strip_prefix("comics/bbbbbbbbbbbbbbbbbbbbbbbb/order/") {
                            // 2 images a chapter; chapter 1's second one fails the first time.
                            let order: u64 = rest.split('/').next().unwrap().parse().unwrap();
                            let docs: Vec<serde_json::Value> = (0..2u64)
                                .map(|i| {
                                    let name = if order == 1 && i == 1 { "flaky-b1p1.jpg".to_string() } else { format!("b{order}p{i}.jpg") };
                                    serde_json::json!({ "media": { "originalName": name, "path": name, "fileServer": server } })
                                })
                                .collect();
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "pages": { "docs": docs, "total": 2, "limit": 40, "page": 1, "pages": 1 }, "ep": { "title": format!("B {order}") } } }),
                            )
                        } else if let Some(q) = path.strip_prefix("users/favourite?s=dd&page=") {
                            // 20 a page, as the real server pages them.
                            let page: usize = q.parse().unwrap_or(1).max(1);
                            let all = favs.lock().unwrap().clone();
                            let docs: Vec<serde_json::Value> = all
                                .iter()
                                .skip((page - 1) * 20)
                                .take(20)
                                .map(
                                    |id| serde_json::json!({ "_id": id, "title": format!("收藏 {id}"), "epsCount": 1 }),
                                )
                                .collect();
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "comics": { "docs": docs, "total": all.len(), "limit": 20, "page": page, "pages": all.len().div_ceil(20).max(1) } } }),
                            )
                        } else if let Some(id) = path.strip_prefix("comics/").and_then(|p| p.strip_suffix("/favourite"))
                        {
                            let mut all = favs.lock().unwrap();
                            let action = if let Some(k) = all.iter().position(|f| f == id) {
                                all.remove(k);
                                "un_favourite"
                            } else {
                                all.insert(0, id.to_string());
                                "favourite"
                            };
                            j(serde_json::json!({ "code": 200, "message": "success", "data": { "action": action } }))
                        } else if let Some(q) = path.strip_prefix("comics/cccccccccccccccccccccccc/comments?page=") {
                            // 40 comments, 20 a page: the last page is exactly full. There is no
                            // page 3, so asking for one fails.
                            let page: u64 = q.parse().unwrap_or(0);
                            if (1..=2).contains(&page) {
                                let docs: Vec<serde_json::Value> = (0..20u64)
                                    .map(|i| {
                                        let k = 40 - (page - 1) * 20 - i;
                                        serde_json::json!({ "_id": format!("c{k:04}"), "content": format!("评论 {k}"), "_user": { "name": "读者" } })
                                    })
                                    .collect();
                                j(
                                    serde_json::json!({ "code": 200, "message": "success", "data": { "comments": { "docs": docs, "total": 40, "limit": 20, "page": page.to_string(), "pages": 2 } } }),
                                )
                            } else {
                                (500, "application/json", br#"{"code":500,"message":"no such page"}"#.to_vec())
                            }
                        } else if let Some(q) = path.strip_prefix("comics?") {
                            // A filtered listing: one comic, named after the filter as the server
                            // decoded it, so a test sees exactly what arrived.
                            let got: Vec<String> = q
                                .split('&')
                                .filter_map(|kv| kv.split_once('='))
                                .filter(|(k, _)| ["c", "t", "a"].contains(k))
                                .map(|(k, v)| format!("{k}={}", crate::book::percent_decode(v)))
                                .collect();
                            let doc =
                                serde_json::json!({ "_id": "6".repeat(24), "title": got.join("|"), "epsCount": 1 });
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "comics": { "docs": [doc], "total": 1, "limit": 20, "page": 1, "pages": 1 } } }),
                            )
                        } else if let Some(id) =
                            ["8".repeat(24), "9".repeat(24)].into_iter().find(|id| path == format!("comics/{id}"))
                        {
                            // A crowded details page: 40 tags, categories, a long author and
                            // uploader; "9…" also has a title of three lines and more.
                            let title = if id.starts_with('9') {
                                "很长的标题".repeat(12)
                            } else {
                                "短标题".to_string()
                            };
                            let tags: Vec<String> = (0..40).map(|i| format!("标签{i}号")).collect();
                            j(serde_json::json!({ "code": 200, "message": "success", "data": { "comic": {
                                "_id": id, "title": title, "author": "作者的名字非常非常长".repeat(6), "epsCount": 1,
                                "pagesCount": 123, "likesCount": 4567, "finished": true,
                                "categories": ["长篇", "全彩", "生肉", "短篇", "同人"], "tags": tags,
                                "description": "简介。".repeat(80), "updated_at": "2026-12-01T09:30:00.000Z",
                                "_creator": { "_id": "c".repeat(24), "name": "上传的人名字也很长".repeat(6) } } } }))
                        } else if path.starts_with(&format!("comics/{}/eps", "8".repeat(24)))
                            || path.starts_with(&format!("comics/{}/eps", "9".repeat(24)))
                        {
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "eps": { "docs": [{ "title": "第1话", "order": 1 }], "total": 1, "limit": 40, "page": 1, "pages": 1 } } }),
                            )
                        } else if path == "comics/random" {
                            let k = batches.fetch_add(1, Ordering::SeqCst);
                            // Each with a cover of its own (a picture the size of a real one).
                            let docs: Vec<serde_json::Value> = (0..20usize)
                                .map(|i| {
                                    let id = format!("7{k:03x}{i:020x}");
                                    let thumb = serde_json::json!({ "fileServer": server, "path": format!("cover-{id}.png") });
                                    serde_json::json!({ "_id": id, "title": format!("随机 {k}-{i}"), "epsCount": 1, "thumb": thumb })
                                })
                                .collect();
                            j(serde_json::json!({ "code": 200, "message": "success", "data": { "comics": docs } }))
                        } else if let Some(q) = path.strip_prefix("comics/advanced-search?page=") {
                            // Search: 2 pages of 20, as the real server gives them now and then:
                            // page 1 lists one comic twice, page 2 starts with page 1's last
                            // comic again (the results moved down a place in between). 38 comics.
                            let page: usize = q.parse().unwrap_or(1).max(1);
                            let ids: Vec<usize> =
                                if page == 1 { (0..19).chain([5]).collect() } else { (18..38).collect() };
                            let docs: Vec<serde_json::Value> = ids
                                .iter()
                                .map(|i| serde_json::json!({ "_id": format!("5{i:023x}"), "title": format!("搜到 {i}"), "epsCount": 1 }))
                                .collect();
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "comics": { "docs": docs, "total": 40, "limit": 20, "page": page, "pages": 2 } } }),
                            )
                        } else if path == format!("comics/{}", "e".repeat(24)) {
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "comic": { "_id": "e".repeat(24), "title": "Comic E", "epsCount": 45 } } }),
                            )
                        } else if let Some(q) = path.strip_prefix(&format!("comics/{}/eps?page=", "e".repeat(24))) {
                            // 45 chapters, 40 a page, newest first; the second page always fails.
                            if q == "1" {
                                let docs: Vec<serde_json::Value> = (6..=45)
                                    .rev()
                                    .map(|o| serde_json::json!({ "title": format!("第{o}话"), "order": 1 }))
                                    .collect();
                                j(
                                    serde_json::json!({ "code": 200, "message": "success", "data": { "eps": { "docs": docs, "total": 45, "limit": 40, "page": 1, "pages": 2 } } }),
                                )
                            } else {
                                (500, "application/json", br#"{"code":500,"message":"oops"}"#.to_vec())
                            }
                        } else if path == "comics/aaaaaaaaaaaaaaaaaaaaaaaa" {
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "comic": { "_id": "aaaaaaaaaaaaaaaaaaaaaaaa", "title": "Comic A", "epsCount": 2 } } }),
                            )
                        } else if path.starts_with("comics/aaaaaaaaaaaaaaaaaaaaaaaa/eps") {
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "eps": { "docs": [{ "title": "Two", "order": 2 }, { "title": "One", "order": 1 }], "total": 2, "limit": 40, "page": 1, "pages": 1 } } }),
                            )
                        } else if path == "users/profile" {
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "user": { "name": "tester", "level": 3, "isPunched": false } } }),
                            )
                        } else if path == "users/punch-in" {
                            j(
                                serde_json::json!({ "code": 200, "message": "success", "data": { "res": { "status": "ok" } } }),
                            )
                        } else {
                            (404, "application/json", br#"{"code":404,"message":"not found"}"#.to_vec())
                        }
                    };
                    let resp = format!("HTTP/1.1 {status} X\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", out.len());
                    let _ = s.write_all(resp.as_bytes()).and_then(|_| s.write_all(&out));
                });
            }
        });
        Fake { api: format!("{base}/"), image_hits, down }
    }

    fn net_for(f: &Fake) -> Net {
        Net { api: f.api.clone(), ..Net::default() }
    }

    /// A picture is given up on after a silence, not after a fixed time: one coming slowly but
    /// steadily arrives whole; one that stops keeps what came (shown cut short, fetched again
    /// later) instead of nothing; and one trickling for ever still ends, at the body's limit.
    #[test]
    fn slow_pictures_end_on_silence_not_on_a_clock() {
        use std::time::{Duration, Instant};
        let f = fake();
        let (idle, body) = (Duration::from_millis(600), Duration::from_millis(2500));
        let c = Client::with_timeouts(net_for(&f), None, idle, body).unwrap();
        let whole = include_bytes!("../testdata/jpeg/huff.jpg").to_vec();
        // Steady, about a second in all: more than the silence allowed, never that long silent.
        let t = Instant::now();
        assert_eq!(c.image(&format!("{}static/trickle-1.jpg", f.api)).unwrap(), whole);
        assert!(t.elapsed() > idle, "came too fast to tell: {:?}", t.elapsed());
        // Half, then silence: ends after the silence (and one more try), with the half kept.
        let t = Instant::now();
        let half = c.image(&format!("{}static/stall-1.jpg", f.api)).unwrap();
        assert_eq!(half, whole[..whole.len() / 2]);
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        assert!(!book::bytes_whole(&half), "kept as cut short");
        // A byte now and then for ever: ends at the body's limit (each try), with what came.
        let t = Instant::now();
        let some = c.image(&format!("{}static/endless-1.jpg", f.api)).unwrap();
        assert!(t.elapsed() < Duration::from_secs(15), "{:?}", t.elapsed());
        assert!(!some.is_empty() && some.len() < 100, "{}", some.len());
    }

    #[test]
    fn names_with_url_characters_reach_the_server_whole() {
        let f = fake();
        let c = Client::new(net_for(&f), Some("TOKEN123".into())).unwrap();
        // Category, tag and author names as the server has them: what arrives (signed as sent,
        // the fake checks the signature) is each name whole, not cut at & or turned by + or %.
        for name in ["百合&女性向", "A+B", "两 个", "a/b", "#1 话", "100%", "a=b?c", "名字　全角"] {
            for kind in ["c", "t", "a"] {
                let l = c.comics_by(kind, name, 1, "dd").unwrap_or_else(|e| panic!("{kind} {name:?}: {e}"));
                assert_eq!(l.comics[0].title, format!("{kind}={name}"), "{kind} {name:?}");
            }
        }
    }

    #[test]
    fn login_browse_and_read_through_the_cache() {
        let f = fake();
        let dir = std::env::temp_dir().join(format!("kpw6-pica-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        // Signed requests reach the auth check; the wrong password is a server error.
        let anon = Client::new(net_for(&f), None).unwrap();
        assert!(matches!(anon.profile(), Err(Error::Auth(_))));
        let e = anon.login("me@example.com", "nope").unwrap_err().to_string();
        assert!(e.contains("invalid email"), "{e}");
        let token = anon.login("me@example.com", "pw").unwrap();
        assert_eq!(token, "TOKEN123");

        let c = Client::new(net_for(&f), Some(token)).unwrap();
        assert_eq!(c.profile().unwrap()["name"], "tester");
        let id = "aaaaaaaaaaaaaaaaaaaaaaaa";
        let eps = c.eps(id).unwrap();
        assert_eq!(eps.iter().map(|e| (e.order, e.title.as_str())).collect::<Vec<_>>(), [(1, "One"), (2, "Two")]);

        // Chapter 2: 3 images across 2 API pages, "tobeimg" rewritten away.
        let (title, list) = chapter(Some(&c), &dir, id, 2).unwrap();
        assert_eq!(title, "Chapter 2");
        assert_eq!(list.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["0001.jpg", "0002.jpg", "0003.jpg"]);
        assert!(list[0].1.ends_with("/static/c2p0.jpg"), "{}", list[0].1);
        // The manifest makes it work without the client.
        assert_eq!(chapter(None, &dir, id, 2).unwrap(), (title, list.clone()));

        let fetch: Arc<dyn Fetch> = Arc::new(Images(Client::new(net_for(&f), None).unwrap()));
        let pages = remote_pages(&dir, id, 2, &list, fetch);
        // Many readers of the same page at once: one download.
        std::thread::scope(|s| {
            for _ in 0..6 {
                s.spawn(|| assert_eq!(pages[1].read().unwrap(), b"IMG:c2p1.jpg"));
            }
        });
        assert_eq!(f.image_hits.lock().unwrap().iter().filter(|h| *h == "c2p1.jpg").count(), 1);
        background(&pages, 2, 2);
        for p in &pages {
            p.read().unwrap();
        }
        let mut hits = f.image_hits.lock().unwrap().clone();
        hits.sort();
        assert_eq!(hits, ["c2p0.jpg", "c2p1.jpg", "c2p2.jpg"], "every page downloaded exactly once");
        assert!(dir.join("cache").join(id).join("2").join("0003.jpg").is_file());

        // While the reader waits for a page it has to download, background downloads start no
        // new page (on a slow network the page waited for gets the bandwidth); then they go on.
        let (title3, list3) = chapter(Some(&c), &dir, id, 3).unwrap();
        let _ = title3;
        let fetch3: Arc<dyn Fetch> = Arc::new(Images(Client::new(net_for(&f), None).unwrap()));
        let pages3 = remote_pages(&dir, id, 3, &list3, fetch3);
        let names3: Vec<String> = list3.iter().map(|(_, u)| u.rsplit('/').next().unwrap().to_string()).collect();
        let hit3 = |f: &Fake| f.image_hits.lock().unwrap().iter().filter(|h| names3.contains(h)).count();
        let waiting = book::reader_waits();
        let (tx3, rx3) = std::sync::mpsc::channel();
        background_then(&pages3, 0, 2, move |_| tx3.send(()).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert_eq!(hit3(&f), 0, "downloaded while the reader waited");
        drop(waiting);
        rx3.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        assert_eq!(hit3(&f), names3.len());

        // Once a chapter is in, `then` runs (once); the next chapter's first pages come ahead,
        // and nothing comes when stopped.
        let (tx, rx) = std::sync::mpsc::channel();
        background_then(&pages, 0, 2, move |_| tx.send(()).unwrap());
        rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        assert!(rx.recv_timeout(std::time::Duration::from_millis(300)).is_err(), "then runs once");
        chapter(Some(&c), &dir, id, 1).unwrap();
        let fetch: Arc<dyn Fetch> = Arc::new(Images(Client::new(net_for(&f), None).unwrap()));
        prefetch_chapter(&dir, id, 1, 2, fetch.clone(), &AtomicBool::new(true));
        prefetch_chapter(&dir, id, 1, 2, fetch, &AtomicBool::new(false));
        let c1: Vec<String> = f.image_hits.lock().unwrap().iter().filter(|h| h.starts_with("c1")).cloned().collect();
        assert_eq!(c1, ["c1p0.jpg", "c1p1.jpg"]);

        // A missing image is an error, not a panic, and leaves no cache file behind.
        let bad = remote_pages(
            &dir,
            id,
            9,
            &[("0001.jpg".into(), format!("{}static/missing.jpg", f.api))],
            Arc::new(Images(Client::new(net_for(&f), None).unwrap())),
        );
        assert!(bad[0].read().unwrap_err().contains("404"));
        assert!(!dir.join("cache").join(id).join("9").join("0001.jpg").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cache_listing_sizes_and_removal() {
        assert_eq!(
            (human_bytes(900), human_bytes(3 << 20), human_bytes(45 << 20), human_bytes(3 << 29)),
            ("1 KB".into(), "3.0 MB".into(), "45 MB".into(), "1.5 GB".into())
        );
        let dir = std::env::temp_dir().join(format!("kpw6-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (id, n) in [("aaa", 2usize), ("bbb", 1)] {
            let e = dir.join("cache").join(id).join("1");
            std::fs::create_dir_all(&e).unwrap();
            for k in 0..n {
                std::fs::write(e.join(format!("{k:04}.jpg")), vec![0u8; 1000]).unwrap();
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::fs::write(dir.join("cache").join("categories.txt"), "x").unwrap();
        // The oldest files go first, down to the size asked for.
        let t = dir.join("trim");
        std::fs::create_dir_all(&t).unwrap();
        for k in 0..5u64 {
            let f = std::fs::File::create(t.join(format!("{k}"))).unwrap();
            f.set_len(1000).unwrap();
            f.set_modified(
                std::time::SystemTime::UNIX_EPOCH
                    + std::time::Duration::from_secs(1_000_000 + [3, 1, 4, 0, 2][k as usize] * 100),
            )
            .unwrap();
        }
        assert_eq!(trim_dir(&t, 5000, 0), (0, 0), "not over");
        assert_eq!(trim_dir(&t, 4999, 2500), (3, 3000));
        let mut left: Vec<String> =
            std::fs::read_dir(&t).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["0", "2"], "the newest two stay");
        std::fs::remove_dir_all(&t).unwrap();
        // Folders that are not comics: cover thumbnails, saved lists.
        for other in ["covers", "lists"] {
            std::fs::create_dir_all(dir.join("cache").join(other)).unwrap();
            std::fs::write(dir.join("cache").join(other).join("x.jpg"), "x").unwrap();
        }
        std::fs::write(dir.join("cache").join("aaa").join("comic.json"), r#"{"_id":"aaa","title":"甲"}"#).unwrap();
        let c = cached(&dir);
        assert_eq!(
            c.iter().map(|c| (c.comic.id.as_str(), c.comic.title.as_str(), c.bytes, c.eps)).collect::<Vec<_>>(),
            // aaa changed last (its details were saved after bbb's page).
            [("aaa", "甲", 2000 + 27, 1), ("bbb", "bbb", 1000, 1)]
        );
        assert!(free_bytes(&dir).is_some_and(|f| f > 0));
        assert!(remove_cached(&dir, "../x").is_err() && remove_cached(&dir, "").is_err());
        remove_cached(&dir, "aaa").unwrap();
        assert_eq!(cached(&dir).len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An image the server says is gone marks the chapter's list as stale: online, the next open
    /// asks for the list again (the chapter was uploaded again); offline the saved list still reads.
    #[test]
    fn a_page_list_with_a_gone_image_is_asked_for_again() {
        let f = fake();
        let dir = std::env::temp_dir().join(format!("kpw6-stale-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let c = Client::new(net_for(&f), Some("TOKEN123".into())).unwrap();
        let fetch: Arc<dyn Fetch> = Arc::new(Images(Client::new(net_for(&f), None).unwrap()));
        let id = "aaaaaaaaaaaaaaaaaaaaaaaa";
        let edir = dir.join("cache").join(id).join("1");
        chapter(Some(&c), &dir, id, 1).unwrap();
        // The list as saved before the chapter was uploaded again: its first image is gone.
        let old = format!("title\tChapter 1\n0001.jpg\t{}static/missing-old.jpg\n", f.api);
        save(&edir.join("pages.tsv"), &old).unwrap();
        let (_, list) = chapter(Some(&c), &dir, id, 1).unwrap();
        let pages = remote_pages(&dir, id, 1, &list, fetch.clone());
        assert!(pages[0].read().unwrap_err().contains("HTTP 404"));
        assert!(edir.join(STALE).exists());
        // Offline: the saved list, as before.
        assert_eq!(chapter(None, &dir, id, 1).unwrap().1, list);
        // Online: the list as the server has it now, kept, and no longer stale.
        let (_, fresh) = chapter(Some(&c), &dir, id, 1).unwrap();
        assert_eq!(fresh.len(), 3);
        assert!(fresh[0].1.ends_with("/static/c1p0.jpg"), "{}", fresh[0].1);
        assert!(!edir.join(STALE).exists());
        assert_eq!(chapter(None, &dir, id, 1).unwrap().1, fresh);
        assert_eq!(remote_pages(&dir, id, 1, &fresh, fetch)[0].read().unwrap(), b"IMG:c1p0.jpg");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A chapter uploaded again: the pages cached from its old list are not shown under the new
    /// one (the same file names, other images), and the chapter is not counted downloaded with
    /// them.
    #[test]
    fn a_chapter_uploaded_again_shows_none_of_its_old_pages() {
        let f = fake();
        let dir = std::env::temp_dir().join(format!("kpw6-reupload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let c = Client::new(net_for(&f), Some("TOKEN123".into())).unwrap();
        let fetch: Arc<dyn Fetch> = Arc::new(Images(Client::new(net_for(&f), None).unwrap()));
        let id = "aaaaaaaaaaaaaaaaaaaaaaaa";
        let edir = dir.join("cache").join(id).join("1");
        // The old upload: 3 pages, the first 2 read (cached), the third gone from the server now.
        let old = format!(
            "title\tChapter 1\n0001.jpg\t{a}static/old0.jpg\n0002.jpg\t{a}static/old1.jpg\n0003.jpg\t{a}static/missing-old2.jpg\n",
            a = f.api
        );
        save(&edir.join("pages.tsv"), &old).unwrap();
        let (_, list) = chapter(Some(&c), &dir, id, 1).unwrap();
        let pages = remote_pages(&dir, id, 1, &list, fetch.clone());
        assert_eq!(pages[0].read().unwrap(), b"IMG:old0.jpg");
        assert_eq!(pages[1].read().unwrap(), b"IMG:old1.jpg");
        assert!(pages[2].read().is_err() && edir.join(STALE).exists());
        // Opened online again: the new list, and every page from it.
        let (_, fresh) = chapter(Some(&c), &dir, id, 1).unwrap();
        assert!(fresh[0].1.ends_with("/static/c1p0.jpg"), "{}", fresh[0].1);
        assert!(!complete_eps(&dir, id).contains(&1), "counted downloaded with the old pages");
        let pages = remote_pages(&dir, id, 1, &fresh, fetch);
        let got: Vec<Vec<u8>> = pages.iter().map(|p| p.read().unwrap()).collect();
        assert_eq!(got, [b"IMG:c1p0.jpg".to_vec(), b"IMG:c1p1.jpg".to_vec(), b"IMG:c1p2.jpg".to_vec()]);
        assert!(complete_eps(&dir, id).contains(&1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An image server (or a proxy before it) that answers 200 with an error page instead of the
    /// picture: it is asked again, and an error page is never kept as the page, where it would
    /// count as downloaded and fail to show for good.
    #[test]
    fn an_error_page_sent_as_a_picture_is_not_kept() {
        let f = fake();
        let dir = std::env::temp_dir().join(format!("kpw6-errpage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fetch: Arc<dyn Fetch> = Arc::new(Images(Client::new(net_for(&f), None).unwrap()));
        let list = [
            ("0001.jpg".to_string(), format!("{}static/errfirst-1.jpg", f.api)),
            ("0002.jpg".to_string(), format!("{}static/errpage-2.jpg", f.api)),
        ];
        let pages = remote_pages(&dir, "aaaaaaaaaaaaaaaaaaaaaaaa", 1, &list, fetch);
        let edir = dir.join("cache").join("aaaaaaaaaaaaaaaaaaaaaaaa").join("1");
        assert_eq!(pages[0].read().unwrap(), b"IMG:errfirst-1.jpg", "asked again");
        let e = pages[1].read().unwrap_err();
        assert!(e.contains("不是图片"), "{e}");
        assert!(!edir.join("0002.jpg").exists(), "the error page kept as the page");
        // One kept by an older version: not whole, so it is downloaded again.
        std::fs::write(edir.join("0002.jpg"), "<html><body>502</body></html>").unwrap();
        assert!(!crate::book::cached_whole(&edir.join("0002.jpg")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn page_lists_cannot_point_outside_the_cache() {
        let f = fake();
        let dir = std::env::temp_dir().join(format!("kpw6-escape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let c = Client::new(net_for(&f), Some("TOKEN123".into())).unwrap();
        let fetch: Arc<dyn Fetch> = Arc::new(Images(Client::new(net_for(&f), None).unwrap()));
        // From the server: the page whose path has a line break in it is left out.
        let id = "dddddddddddddddddddddddd";
        let (_, first) = chapter(Some(&c), &dir, id, 1).unwrap();
        assert_eq!(first.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(), ["0001.jpg"]);
        // Read back from pages.tsv (offline), nothing new appears, and reading writes only there.
        let (_, again) = chapter(None, &dir, id, 1).unwrap();
        assert_eq!(again, first);
        for p in remote_pages(&dir, id, 1, &again, fetch.clone()) {
            p.read().unwrap();
        }
        assert!(!dir.join("escaped.jpg").exists());
        // A pages.tsv with a path in it (an older version's, or edited) is not used: offline
        // that is an error, online the list is fetched again; and the chapter is not complete.
        let edir = dir.join("cache").join(id).join("2");
        std::fs::create_dir_all(&edir).unwrap();
        let outside = dir.join("outside.jpg");
        for bad in ["../../../outside.jpg", "/tmp/outside.jpg", "0001.jpg/../../x.jpg", "1.jpg", "0001.exe", ""] {
            let text = format!("title\tT\n0001.jpg\thttp://a/static/1.jpg\n{bad}\thttp://a/static/2.jpg\n");
            save(&edir.join("pages.tsv"), &text).unwrap();
            std::fs::write(edir.join("0001.jpg"), b"x").unwrap();
            assert!(chapter(None, &dir, id, 2).is_err(), "{bad:?} was trusted");
            assert!(!complete_eps(&dir, id).contains(&2), "{bad:?} counted as complete");
        }
        save(&edir.join("pages.tsv"), "title\tT\n0001.jpg\tfile:///etc/passwd\n").unwrap();
        assert!(chapter(None, &dir, id, 2).is_err(), "a non-http URL was trusted");
        let (_, fetched) = chapter(Some(&c), &dir, id, 2).unwrap();
        assert_eq!(fetched.len(), 1);
        assert!(!outside.exists());
        // What `chapter` itself writes passes.
        for ok in ["0001.jpg", "0042.png", "0007.webp", "0100.gif", "12345.jpg"] {
            assert!(page_file_ok(ok), "{ok}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_chapters_get_a_second_try() {
        let f = fake();
        let dir = std::env::temp_dir().join(format!("kpw6-again-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("token"), "TOKEN123").unwrap();
        std::fs::write(dir.join("net.conf"), format!("api = {}\n", f.api)).unwrap();
        let id = "bbbbbbbbbbbbbbbbbbbbbbbb";
        let d = Download::start(&dir, id, vec![1, 2]).unwrap();
        let t0 = std::time::Instant::now();
        while !d.status().finished {
            assert!(t0.elapsed() < std::time::Duration::from_secs(20), "download did not finish");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let st = d.status();
        assert_eq!((st.eps_done, st.eps_failed, st.eps_total, st.pages), (2, 0, 2, 4));
        let hits = f.image_hits.lock().unwrap().clone();
        assert_eq!(hits.iter().filter(|h| h.starts_with("flaky")).count(), 2, "{hits:?}");
        assert_eq!(hits.iter().filter(|h| *h == "b1p0.jpg").count(), 1, "the page that came is not asked for again");
        assert_eq!(complete_eps(&dir, id), [1, 2].into_iter().collect());
        assert!(is_kept(&dir, id));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// testdata/jpeg/huff.jpg cut off at four fifths, its end marker put back: whole by its
    /// ends, but its data ends early.
    pub(crate) fn short_jpeg() -> Vec<u8> {
        let good = include_bytes!("../testdata/jpeg/huff.jpg");
        let mut b = good[..good.len() * 4 / 5].to_vec();
        b.extend_from_slice(&[0xFF, 0xD9]);
        b
    }

    /// A cover as the server sends one: 600x800, bigger than a cover is shown, with detail in it
    /// (made once).
    pub(crate) fn cover_png() -> Vec<u8> {
        static PNG: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        PNG.get_or_init(|| {
            let (w, h) = (600u32, 800u32);
            let px: Vec<u8> = (0..w * h).map(|i| ((i % w) ^ (i / w)).wrapping_mul(37) as u8).collect();
            let mut out = Vec::new();
            let mut e = png::Encoder::new(&mut out, w, h);
            e.set_color(png::ColorType::Grayscale);
            e.set_depth(png::BitDepth::Eight);
            e.write_header().and_then(|mut wr| wr.write_image_data(&px)).unwrap();
            out
        })
        .clone()
    }

    /// Pages downloaded to keep (下载 in the app, `pica get`) whose JPEG data ends early are
    /// downloaded again once while the network is up; the same again is kept (the server's own
    /// copy). Only the page that came short is asked twice.
    #[test]
    fn downloads_kept_for_offline_ask_again_for_a_page_that_ends_early() {
        let f = fake();
        let dir = dl_dir(&f, "dl-short");
        let id = "aaaaaaaaaaaaaaaaaaaaaaaa";
        let good = include_bytes!("../testdata/jpeg/huff.jpg").to_vec();
        assert!(crate::book::bytes_whole(&short_jpeg()) && crate::img::decode::jpeg_short(&short_jpeg()));
        assert!(!crate::img::decode::jpeg_short(&good));
        // Page lists saved before (each name says how the fake serves it).
        let list = |order: u64| {
            let edir = dir.join("cache").join(id).join(order.to_string());
            std::fs::create_dir_all(&edir).unwrap();
            let a = &f.api;
            let tsv = format!(
                "title\tC{order}\n0001.jpg\t{a}static/shortfirst-{order}.jpg\n0002.jpg\t{a}static/shortalways-{order}.jpg\n0003.jpg\t{a}static/plain-{order}.jpg\n"
            );
            std::fs::write(edir.join("pages.tsv"), tsv).unwrap();
            edir
        };
        let check = |edir: &Path, order: u64| {
            let hits = f.image_hits.lock().unwrap().clone();
            let n = |name: String| hits.iter().filter(|h| **h == name).count();
            assert_eq!(n(format!("shortfirst-{order}.jpg")), 2, "{hits:?}");
            assert_eq!(n(format!("shortalways-{order}.jpg")), 2, "{hits:?}");
            assert_eq!(n(format!("plain-{order}.jpg")), 1, "{hits:?}");
            assert_eq!(std::fs::read(edir.join("0001.jpg")).unwrap(), good);
            assert_eq!(std::fs::read(edir.join("0002.jpg")).unwrap(), short_jpeg());
        };
        // 下载 in the app.
        let edir = list(1);
        let d = Download::start(&dir, id, vec![1]).unwrap();
        assert_eq!(finish(&d, 20).eps_done, 1);
        check(&edir, 1);
        // `kpw6 pica get`.
        let edir = list(2);
        get_with(&dir, &[id.to_string(), "2".into()], 0).unwrap();
        check(&edir, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A logged-in cache dir against the fake server.
    pub(crate) fn dl_dir(f: &Fake, name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kpw6-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("token"), "TOKEN123").unwrap();
        std::fs::write(dir.join("net.conf"), format!("api = {}\n", f.api)).unwrap();
        dir
    }

    /// Wi-Fi that is down on the probe calls (counted from 1) that `down` picks.
    fn test_wifi(down: fn(usize) -> bool, wait_ms: u64) -> Wifi {
        let n = AtomicUsize::new(0);
        Wifi {
            down: Arc::new(move || down(n.fetch_add(1, Ordering::SeqCst) + 1)),
            wait: std::time::Duration::from_millis(wait_ms),
            poll: std::time::Duration::from_millis(5),
        }
    }

    pub(crate) fn finish(d: &Download, secs: u64) -> DlStatus {
        let t0 = std::time::Instant::now();
        while !d.status().finished {
            assert!(t0.elapsed() < std::time::Duration::from_secs(secs), "download did not finish");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        d.status()
    }

    /// A chapter downloaded while the server lists one of its images without media: the other
    /// images keep their places (the third is 0003, not 0002), the chapter is not counted done
    /// while it is short, and the pass at the end of the download asks for it again and makes
    /// it whole.
    #[test]
    fn a_chapter_downloaded_short_is_made_whole() {
        let f = fake();
        let dir = dl_dir(&f, "pica-dl-short");
        let id = "6".repeat(24);
        let d = Download::start(&dir, &id, vec![1]).unwrap();
        let st = finish(&d, 20);
        assert_eq!((st.eps_done, st.eps_failed), (1, 0));
        assert!(complete_eps(&dir, &id).contains(&1), "left short");
        let edir = dir.join("cache").join(&id).join("1");
        let text = std::fs::read_to_string(edir.join("pages.tsv")).unwrap();
        let files: Vec<&str> = text.lines().skip(1).map(|l| l.split('\t').next().unwrap()).collect();
        assert_eq!(files, ["0001.jpg", "0002.jpg", "0003.jpg"]);
        for (k, f) in files.iter().enumerate() {
            assert_eq!(std::fs::read(edir.join(f)).unwrap(), format!("IMG:s{k}.jpg").as_bytes(), "{f}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An expired login: the download stops at the first chapter the server turns down instead
    /// of failing every chapter left, and says why.
    #[test]
    fn cache_rm_leaves_a_comic_the_app_is_downloading() {
        let dir = std::env::temp_dir().join(format!("kpw6-cache-rm-dl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let id = "abcdef0123456789abcdef01";
        let page = dir.join("cache").join(id).join("1").join("0001.jpg");
        std::fs::create_dir_all(page.parent().unwrap()).unwrap();
        std::fs::write(&page, b"jpeg").unwrap();
        // The app has it downloading (or waiting; with the app closed it resumes at the next
        // start): the command line leaves it and says where to delete it.
        save_downloads(&dir, &format!("{id}\t1,2\n"));
        let e = cache_cmd(&dir, &["rm".into(), id.into()]).unwrap_err();
        assert!(e.contains("已下载") && e.contains(id), "{e}");
        assert!(page.exists(), "deleted under the app's download");
        assert_eq!(load_downloads(&dir).len(), 1);
        // Out of the downloads: deleted.
        save_downloads(&dir, "");
        cache_cmd(&dir, &["rm".into(), id.into()]).unwrap();
        assert!(!dir.join("cache").join(id).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `kpw6 pica get` with a chapter listed short (an image without media): as the app's
    /// downloads, it is not taken as complete; it is asked for once more at the end and made
    /// whole, and one that stays short fails the command.
    #[test]
    fn get_makes_a_short_chapter_whole_or_fails() {
        let f = fake();
        let dir = dl_dir(&f, "get-short");
        let id = "4".repeat(24);
        get_with(&dir, &[id.clone(), "1".into()], 0).unwrap();
        assert!(complete_eps(&dir, &id).contains(&1), "left short");
        let edir = dir.join("cache").join(&id).join("1");
        assert_eq!(std::fs::read(edir.join("0002.jpg")).unwrap(), b"IMG:g41.jpg");
        assert_eq!(std::fs::read(edir.join("0003.jpg")).unwrap(), b"IMG:g42.jpg");
        let id = "3".repeat(24);
        let e = get_with(&dir, &[id.clone(), "1".into()], 0).unwrap_err();
        assert!(e.contains("1 话没有下载完整"), "{e}");
        assert!(!complete_eps(&dir, &id).contains(&1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A chapter listed short (an image without media) is not complete, but what came of it
    /// reads offline, from a list kept apart; the whole list, once it comes, takes its place.
    #[test]
    fn a_short_chapter_reads_offline_from_what_came() {
        let f = fake();
        let dir = dl_dir(&f, "short-offline");
        let c = Client::new(net_for(&f), Some("TOKEN123".into())).unwrap();
        let id = "3".repeat(24);
        let (_, online) = chapter(Some(&c), &dir, &id, 1).unwrap();
        assert_eq!(online.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(), ["0001.jpg", "0003.jpg"]);
        let (title, offline) = chapter(None, &dir, &id, 1).unwrap();
        assert_eq!((title.as_str(), offline), ("Get", online.clone()));
        assert!(!complete_eps(&dir, &id).contains(&1), "a short chapter counted complete");
        // Online with the server failing: what came before, too.
        f.down.store(true, Ordering::SeqCst);
        assert_eq!(chapter(Some(&c), &dir, &id, 1).unwrap().1, online);
        f.down.store(false, Ordering::SeqCst);
        // A whole list: the part kept apart goes.
        let id = "a".repeat(24);
        let edir = dir.join("cache").join(&id).join("1");
        std::fs::create_dir_all(&edir).unwrap();
        std::fs::write(edir.join(PART), "title\tOld\n0001.jpg\thttps://x/0.jpg\n").unwrap();
        let (_, whole) = chapter(Some(&c), &dir, &id, 1).unwrap();
        assert_eq!(whole.len(), 3);
        assert!(!edir.join(PART).exists() && edir.join("pages.tsv").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The Kindle's storage stops taking writes during a download (read-only after an error, or
    /// lent to a computer): the download stops at once and says why, with the chapters left not
    /// failed (they wait, as for low space), instead of failing every page of every chapter.
    #[test]
    fn a_download_stops_when_the_storage_cannot_be_written() {
        let f = fake();
        let dir = dl_dir(&f, "dl-read-only");
        let id = "a".repeat(24);
        crate::atomic::READ_ONLY.lock().unwrap().push(dir.join("cache"));
        let d = Download::start(&dir, &id, vec![1, 2]).unwrap();
        let st = finish(&d, 20);
        crate::atomic::READ_ONLY.lock().unwrap().retain(|p| !p.starts_with(&dir));
        assert!(st.no_write, "{st:?}");
        assert_eq!((st.eps_done, st.eps_failed), (0, 0));
        assert!(f.image_hits.lock().unwrap().len() <= 3, "went on downloading: {:?}", f.image_hits.lock().unwrap());
        assert!(cannot_write("x: Read-only file system (os error 30)") && cannot_write("x: (os error 28)"));
        assert!(!cannot_write("图片下载失败：network is unreachable"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_on_a_full_kindle_stops_and_says_so() {
        let f = fake();
        let dir = dl_dir(&f, "get-full");
        let id = "aaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        // Less free than the app's downloads keep: nothing is fetched, and the error says why.
        let e = get_with(&dir, &[id.clone(), "all".into()], u64::MAX).unwrap_err();
        assert!(e.contains("空间不足") && e.contains("2 话"), "{e}");
        assert!(f.image_hits.lock().unwrap().is_empty(), "pages fetched onto a full disk");
        // With room: the same comic downloads.
        get_with(&dir, &[id, "all".into()], 0).unwrap();
        assert!(!f.image_hits.lock().unwrap().is_empty());
        // A write the disk has no room for, as a page's error reads: told apart from others.
        let full = std::fs::write("/dev/full", b"page").unwrap_err();
        assert!(disk_full(&format!("/x/cache/c/1/0001.jpg: {full}")), "{full}");
        assert!(!disk_full("/x/cache/c/1/0001.jpg: File too large (os error 27)"));
        assert!(!disk_full("图片下载失败：network is unreachable"));
        assert!(full_hint(&dir).contains("cache rm"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_expired_login_stops_a_download() {
        let f = fake();
        let dir = dl_dir(&f, "dl-expired");
        std::fs::write(dir.join("token"), "EXPIRED").unwrap();
        let d = Download::start(&dir, "aaaaaaaaaaaaaaaaaaaaaaaa", vec![1, 2, 3]).unwrap();
        let st = finish(&d, 20);
        assert!(st.logged_out && !st.low_space, "{st:?}");
        assert_eq!((st.eps_done, st.eps_failed, st.pages), (0, 0, 0));
        assert!(f.image_hits.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A comic downloaded without being opened online: its details and chapter list are saved
    /// as the download starts (it opens offline under its title); ones saved before are kept.
    #[test]
    fn a_download_saves_the_details_it_lacks() {
        let f = fake();
        let dir = dl_dir(&f, "dl-details");
        let id = "aaaaaaaaaaaaaaaaaaaaaaaa";
        let cdir = dir.join("cache").join(id);
        let d = Download::start(&dir, id, vec![1]).unwrap();
        assert_eq!(finish(&d, 20).eps_done, 1);
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cdir.join("comic.json")).unwrap()).unwrap();
        assert_eq!(pica::comic_from(&raw).title, "Comic A");
        assert_eq!(std::fs::read_to_string(cdir.join("eps.tsv")).unwrap(), "1\tOne\n2\tTwo\n");
        std::fs::write(cdir.join("eps.tsv"), "1\t第一话\n").unwrap();
        let d = Download::start(&dir, id, vec![2]).unwrap();
        assert_eq!(finish(&d, 20).eps_done, 1);
        assert_eq!(std::fs::read_to_string(cdir.join("eps.tsv")).unwrap(), "1\t第一话\n", "saved list replaced");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_wifi_drop_puts_the_chapter_back_and_counts_each_page_once() {
        let f = fake();
        let dir = dl_dir(&f, "wifi-drop");
        let id = "bbbbbbbbbbbbbbbbbbbbbbbb";
        // Chapter 1: up before it (call 1), its flaky page fails and Wi-Fi is down then (2),
        // still down while it waits (3), back (4): it is tried again at once.
        let d = Download::start_with(&dir, id, vec![1, 2], test_wifi(|n| n == 2 || n == 3, 60_000)).unwrap();
        let st = finish(&d, 20);
        assert_eq!((st.eps_done, st.eps_failed, st.eps_total, st.pages), (2, 0, 2, 4));
        let hits = f.image_hits.lock().unwrap().clone();
        assert_eq!(hits.iter().filter(|h| h.starts_with("flaky")).count(), 2, "{hits:?}");
        assert_eq!(hits.iter().filter(|h| *h == "b1p0.jpg").count(), 1, "the page that came is not asked for again");
        // Tried again as soon as Wi-Fi was back, not left for the end.
        let last = |n: &str| hits.iter().rposition(|h| h == n).unwrap();
        assert!(last("flaky-b1p1.jpg") < last("b2p0.jpg"), "{hits:?}");
        assert_eq!(complete_eps(&dir, id), [1, 2].into_iter().collect());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_wifi_for_the_whole_wait_stops_it_for_wifi_and_fetches_nothing() {
        let f = fake();
        let dir = dl_dir(&f, "wifi-gone");
        let id = "bbbbbbbbbbbbbbbbbbbbbbbb";
        let d = Download::start_with(&dir, id, vec![1, 2, 3], test_wifi(|_| true, 50)).unwrap();
        let st = finish(&d, 20);
        assert_eq!((st.eps_done, st.eps_failed, st.eps_total, st.pages, st.low_space), (0, 0, 3, 0, false));
        assert!(st.no_wifi);
        assert!(f.image_hits.lock().unwrap().is_empty());
        assert!(complete_eps(&dir, id).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stop_while_waiting_for_wifi_ends_it_with_nothing_failed() {
        let f = fake();
        let dir = dl_dir(&f, "wifi-stop");
        let id = "bbbbbbbbbbbbbbbbbbbbbbbb";
        let d = Download::start_with(&dir, id, vec![1, 2], test_wifi(|_| true, 60_000)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!d.status().finished, "it waits for Wi-Fi");
        d.stop.store(true, Ordering::Relaxed);
        let st = finish(&d, 5);
        assert_eq!((st.eps_done, st.eps_failed, st.pages), (0, 0, 0));
        assert!(f.image_hits.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_chapter_is_an_error_and_never_complete() {
        let f = fake();
        let dir = std::env::temp_dir().join(format!("kpw6-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let token = Client::new(net_for(&f), None).unwrap().login("me@example.com", "pw").unwrap();
        let c = Client::new(net_for(&f), Some(token)).unwrap();
        let id = "eeeeeeeeeeeeeeeeeeeeeeee";
        let e = chapter(Some(&c), &dir, id, 1).unwrap_err();
        assert!(e.contains("没有图片"), "{e}");
        // Nothing saved for it, so it is neither read offline nor counted as downloaded.
        assert!(!dir.join("cache").join(id).join("1").join("pages.tsv").exists());
        assert!(chapter(None, &dir, id, 1).is_err());
        assert!(complete_eps(&dir, id).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A chapter with an empty or cut-short page in the cache is not complete.
    #[test]
    fn chapters_with_broken_pages_are_not_complete() {
        let dir = std::env::temp_dir().join(format!("kpw6-broken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let id = "aaaaaaaaaaaaaaaaaaaaaaaa";
        let jpg = include_bytes!("../testdata/jpeg/gray.jpg");
        for (order, second) in [(1u64, &jpg[..]), (2, &[][..]), (3, &jpg[..jpg.len() / 2])] {
            let edir = dir.join("cache").join(id).join(order.to_string());
            save(&edir.join("pages.tsv"), "title\tT\n0001.jpg\thttp://a/1.jpg\n0002.jpg\thttp://a/2.jpg\n").unwrap();
            std::fs::write(edir.join("0001.jpg"), jpg).unwrap();
            std::fs::write(edir.join("0002.jpg"), second).unwrap();
        }
        assert_eq!(complete_eps(&dir, id), [1].into_iter().collect());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Several writers saving the same file at once (opening a chapter while it is prefetched and
    /// downloaded): every save works, and the file ends up as one of them, whole.
    #[test]
    fn saves_of_one_file_at_once_all_work() {
        let dir = std::env::temp_dir().join(format!("kpw6-save-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("cache").join("x").join("1").join("pages.tsv");
        let texts: Vec<String> =
            (0..8).map(|t| format!("title\tT{t}\n{}", "0001.jpg\thttp://a/1\n".repeat(50))).collect();
        let failed: usize = std::thread::scope(|s| {
            let hs: Vec<_> =
                texts.iter().map(|t| s.spawn(|| (0..30).filter(|_| save(&path, t).is_err()).count())).collect();
            hs.into_iter().map(|h| h.join().unwrap()).sum()
        });
        assert_eq!(failed, 0, "saves failed");
        assert!(texts.contains(&std::fs::read_to_string(&path).unwrap()));
        let left: Vec<_> =
            std::fs::read_dir(path.parent().unwrap()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, ["pages.tsv"], "temporary files left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn downloads_go_on_after_a_restart() {
        let dir = std::env::temp_dir().join(format!("kpw6-dls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = ("a00000000000000000000001", "b00000000000000000000002");
        let text = downloads_text(&[(a, &[1, 2, 3]), (b, &[7])]);
        save_downloads(&dir, &format!("{text}../x\t1\nbad line\n"));
        assert_eq!(load_downloads(&dir), vec![(a.to_string(), vec![1, 2, 3]), (b.to_string(), vec![7])]);
        save_downloads(&dir, "");
        assert!(!dir.join(DOWNLOADS).exists() && load_downloads(&dir).is_empty());
        save_downloads(&dir, "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A different image quality chosen in 设置 after a download: the chapters already here
    /// stay downloaded (their saved page lists are kept, nothing is fetched again), and one
    /// left half done gets only its missing pages.
    #[test]
    fn a_new_image_quality_does_not_download_again() {
        let f = fake();
        let dir = dl_dir(&f, "pica-quality");
        let id = "bbbbbbbbbbbbbbbbbbbbbbbb";
        let d = Download::start(&dir, id, vec![2, 3]).unwrap();
        assert_eq!(tests::finish(&d, 20).eps_done, 2);
        // Chapter 3 lost a page (a download cut off).
        std::fs::remove_file(dir.join("cache").join(id).join("3").join("0002.jpg")).unwrap();
        cycle_net(&dir, "quality").unwrap();
        assert_ne!(load_net(&dir).quality, "original");
        assert_eq!(complete_eps(&dir, id), HashSet::from([2]));
        let before = f.image_hits.lock().unwrap().len();
        let d = Download::start(&dir, id, vec![2, 3]).unwrap();
        let st = tests::finish(&d, 20);
        assert_eq!((st.eps_done, st.eps_failed), (2, 0));
        assert_eq!(f.image_hits.lock().unwrap()[before..], ["b3p1.jpg"], "only the missing page");
        assert_eq!(complete_eps(&dir, id), HashSet::from([2, 3]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A damaged downloads.tsv (a bad byte from a flash or FAT error, or a last line cut off by
    /// a power loss) costs only what is damaged: the rest of the queue still comes back.
    #[test]
    fn a_damaged_download_list_keeps_what_is_whole() {
        let dir = std::env::temp_dir().join(format!("kpw6-dls-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b, c) = ("a00000000000000000000001", "b00000000000000000000002", "c00000000000000000000003");
        let mut raw = format!("{a}\t1,2\n").into_bytes();
        // An id with a damaged byte is not trusted.
        raw.extend(b"a0000000000000000000\xff004\t5\n");
        // Chapters with a damaged byte, a 0 or junk are left out; the others stay.
        raw.extend(format!("{b}\t7,").as_bytes());
        raw.extend(b"\xff8,0,x,,9\n");
        // The last line cut off: in the middle of the list, or before the tab.
        raw.extend(format!("{c}\t4,").as_bytes());
        raw.extend(b"\nd0000000000");
        std::fs::write(dir.join(DOWNLOADS), &raw).unwrap();
        assert_eq!(
            load_downloads(&dir),
            vec![(a.to_string(), vec![1, 2]), (b.to_string(), vec![7, 9]), (c.to_string(), vec![4])]
        );
        // A file that is all junk is no download at all.
        std::fs::write(dir.join(DOWNLOADS), b"\xff\xfe\x00\t\n\n\t1").unwrap();
        assert!(load_downloads(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A chapter asked for while its comic downloads waits in the queue on a line of its own:
    /// after a restart it is still there, with the comic's other chapters (each once).
    #[test]
    fn a_comic_on_two_download_lines_keeps_both() {
        let dir = std::env::temp_dir().join(format!("kpw6-dls2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = ("a00000000000000000000001", "b00000000000000000000002");
        save_downloads(&dir, &downloads_text(&[(a, &[1, 2, 2]), (b, &[7]), (a, &[2, 5]), (b, &[])]));
        assert_eq!(load_downloads(&dir), vec![(a.to_string(), vec![1, 2, 5]), (b.to_string(), vec![7])]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A damaged byte in a downloaded chapter's page list: in the title line it costs nothing (the
    /// chapter still reads offline and counts as complete); in a URL the list is not trusted.
    #[test]
    fn a_damaged_byte_in_a_page_list() {
        let dir = std::env::temp_dir().join(format!("kpw6-pages-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let id = "eeeeeeeeeeeeeeeeeeeeeeee";
        let edir = dir.join("cache").join(id).join("1");
        std::fs::create_dir_all(&edir).unwrap();
        std::fs::write(edir.join("0001.jpg"), [0xff, 0xd8, 0xff, 0xe0, 0, 0, 0xff, 0xd9]).unwrap();
        let mut raw = b"title\t\xe7\xac\xac1\xff\n".to_vec();
        raw.extend_from_slice(b"0001.jpg\thttp://a/static/1.jpg\n");
        std::fs::write(edir.join("pages.tsv"), &raw).unwrap();
        let (title, pages) = chapter(None, &dir, id, 1).unwrap();
        assert_eq!((title.as_str(), pages.len()), ("第1\u{FFFD}", 1));
        assert!(complete_eps(&dir, id).contains(&1));
        std::fs::write(edir.join("pages.tsv"), b"title\tT\n0001.jpg\thttp://a/st\xffatic/1.jpg\n").unwrap();
        assert!(chapter(None, &dir, id, 1).is_err());
        assert!(!complete_eps(&dir, id).contains(&1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The chapter last read of a comic read long ago, then 300 others: still known (for
    /// 继续阅读 · 第 N 话, and to keep that chapter when the reading cache is trimmed).
    #[test]
    fn the_last_chapter_of_a_comic_read_long_ago_is_kept() {
        let dir = std::env::temp_dir().join(format!("kpw6-last-ep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        last_ep_store(&dir, "old").save(7, 0, "").unwrap();
        last_ep_store(&dir, "old").settle();
        let newer: String = (0..300).rev().map(|i| format!("pica:c{i}\t2\t0\t\n")).collect();
        let text = std::fs::read_to_string(dir.join("last-ep.txt")).unwrap();
        std::fs::write(dir.join("last-ep.txt"), newer + &text).unwrap();
        last_ep_store(&dir, "new").save(1, 0, "").unwrap();
        last_ep_store(&dir, "new").settle();
        assert_eq!(last_ep(&dir, "old"), Some(7));
        assert_eq!(last_eps(&dir).len(), 302);
        // A damaged byte costs its own line only.
        let mut raw = std::fs::read(dir.join("last-ep.txt")).unwrap();
        raw.extend_from_slice(b"pica:x\xff\t3\t0\t\n");
        std::fs::write(dir.join("last-ep.txt"), raw).unwrap();
        assert_eq!(last_eps(&dir).get("old"), Some(&7));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_net_conf_loses_only_its_bad_lines() {
        let dir = std::env::temp_dir().join(format!("kpw6-net-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut text =
            b"quality=low\nthis is not a setting\nquality=best\ncolour=red\nproxy=socks5://127.0.0.1:1080\nip=1\n"
                .to_vec();
        text.extend_from_slice(b"\xff\xfe=1\n");
        std::fs::write(dir.join("net.conf"), &text).unwrap();
        let n = load_net(&dir);
        assert_eq!((n.quality.as_str(), n.proxy.as_deref(), n.ip), ("low", Some("socks5://127.0.0.1:1080"), None));
        let bad = net_problems(&dir);
        assert_eq!(bad.len(), 5, "{bad:?}");
        assert!(bad.iter().all(|b| b.starts_with("net.conf: ")), "{bad:?}");
        // Usable: requests can be made with what is left.
        assert!(client(&dir, false).is_ok());
        // A change from the settings screen saves what is usable, so the file is whole again.
        cycle_net(&dir, "quality").unwrap();
        assert!(net_problems(&dir).is_empty(), "{:?}", net_problems(&dir));
        assert_eq!(load_net(&dir).proxy.as_deref(), Some("socks5://127.0.0.1:1080"));
        // A proxy the HTTP client cannot use is turned down when it is set.
        let mut n = Net::default();
        assert!(set_net(&mut n, "proxy", "http://").is_err());
        assert!(set_net(&mut n, "proxy", "socks5://127.0.0.1:1080").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_api_line_no_request_could_reach_is_skipped() {
        let mut n = Net::default();
        for bad in [
            "http://",
            "https://",
            "http:///x",
            "http://exa mple.com",
            "https://a.com:99999/",
            "https://a.com:0/",
            "https://a.com:x/",
            "http://[::1",
            "http://user@:80/",
            "http://a.com/?x=1",
            "ftp://a.com/",
            "a.com",
        ] {
            assert!(set_net(&mut n, "api", bad).is_err(), "{bad} was taken");
            assert_eq!(n.api, pica::API, "{bad} changed the server");
        }
        for (good, kept) in [
            ("http://127.0.0.1:8765", "http://127.0.0.1:8765/"),
            ("https://example.com/api/", "https://example.com/api/"),
            ("HTTPS://Example.com", "https://Example.com/"),
            ("http://[::1]:8080", "http://[::1]:8080/"),
            ("http://[::1]", "http://[::1]/"),
        ] {
            set_net(&mut n, "api", good).unwrap_or_else(|e| panic!("{good}: {e}"));
            assert_eq!(n.api, kept);
        }
        // In net.conf: skipped and said, and the usual server is used.
        let dir = std::env::temp_dir().join(format!("kpw6-net-api-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("net.conf"), "quality=low\napi=http://exa mple.com\n").unwrap();
        let bad = net_problems(&dir);
        assert!(bad.len() == 1 && bad[0].contains("api=http://exa mple.com"), "{bad:?}");
        if std::env::var_os("KPW6_PICA_API").is_none() {
            assert_eq!((load_net(&dir).api.as_str(), load_net(&dir).quality.as_str()), (pica::API, "low"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The Kindle's clock set back (a flat battery resets it to an old date): what was made
    /// before has times in the future. The trims take those first, as not used since, and keep
    /// what was shown or read after the clock went back; a few seconds ahead is just now.
    #[test]
    fn trims_after_the_clock_went_back() {
        let dir = std::env::temp_dir().join(format!("kpw6-clock-back-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = std::time::SystemTime::now();
        let (day, ahead) = (std::time::Duration::from_secs(86400), |d: u64| now + std::time::Duration::from_secs(d));
        let covers = dir.join("covers");
        std::fs::create_dir_all(&covers).unwrap();
        for (name, at) in [("before", ahead(30 * 86400)), ("today", now - day / 24), ("just-now", ahead(2))] {
            let f = std::fs::File::create(covers.join(name)).unwrap();
            f.set_len(1000).unwrap();
            f.set_modified(at).unwrap();
        }
        assert_eq!(trim_dir(&covers, 2999, 2000), (1, 1000));
        assert!(!covers.join("before").exists(), "a cover from before the clock went back stayed");
        assert!(covers.join("today").exists() && covers.join("just-now").exists());

        let chapter = |order: u64, at: std::time::SystemTime| {
            let e = dir.join("cache").join("aaa").join(order.to_string());
            std::fs::create_dir_all(&e).unwrap();
            std::fs::write(e.join("0001.jpg"), vec![0u8; 1000]).unwrap();
            std::fs::File::open(&e).unwrap().set_modified(at).unwrap();
        };
        std::fs::create_dir_all(dir.join("cache")).unwrap();
        std::fs::write(dir.join("cache/.kept-v1"), b"").unwrap();
        chapter(1, ahead(30 * 86400));
        chapter(2, now - day / 24);
        chapter(3, now - day / 12);
        std::fs::write(dir.join("cache/aaa").join(ONLINE), b"").unwrap();
        assert_eq!(trim_reading_cache(&dir, 2999), (1, 1000));
        assert!(!dir.join("cache/aaa/1").exists(), "a chapter read before the clock went back stayed");
        assert!(dir.join("cache/aaa/2").exists() && dir.join("cache/aaa/3").exists());

        // A comic only looked at before the clock went back is cleaned away too; one looked at
        // since still waits its hour.
        for (id, at) in [("b".repeat(24), ahead(30 * 86400)), ("c".repeat(24), now)] {
            let cdir = dir.join("cache").join(&id);
            std::fs::create_dir_all(&cdir).unwrap();
            for f in ["comic.json", "eps.tsv"] {
                std::fs::write(cdir.join(f), "{}").unwrap();
                std::fs::File::open(cdir.join(f)).unwrap().set_modified(at).unwrap();
            }
            std::fs::File::open(&cdir).unwrap().set_modified(at).unwrap();
        }
        trim_reading_cache(&dir, 0);
        assert!(!dir.join("cache").join("b".repeat(24)).exists(), "looked at before the clock went back, kept");
        assert!(dir.join("cache").join("c".repeat(24)).exists(), "looked at just now, cleaned");

        // 已下载, the newest first: one downloaded today comes before one from before the clock
        // went back.
        let _ = std::fs::remove_dir_all(dir.join("cache"));
        for (id, at) in [("before", ahead(30 * 86400)), ("today", now - day / 24)] {
            let ch = dir.join("cache").join(id).join("1");
            std::fs::create_dir_all(&ch).unwrap();
            std::fs::write(ch.join("0001.jpg"), b"x").unwrap();
            mark_kept(&dir, id);
            std::fs::File::open(&ch).unwrap().set_modified(at).unwrap();
            std::fs::File::open(ch.parent().unwrap()).unwrap().set_modified(at).unwrap();
        }
        let order: Vec<String> = cached(&dir).into_iter().map(|c| c.comic.id).collect();
        assert_eq!(order, ["today", "before"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reading_cache_limit_spares_downloads() {
        let dir = std::env::temp_dir().join(format!("kpw6-readcache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chapter = |id: &str, order: u64, age: u64| {
            let e = dir.join("cache").join(id).join(order.to_string());
            std::fs::create_dir_all(&e).unwrap();
            std::fs::write(e.join("0001.jpg"), vec![0u8; 1000]).unwrap();
            let f = std::fs::File::open(&e).unwrap();
            f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(age * 100)).unwrap();
        };
        // There before the limit existed: counted as downloaded the first time, never trimmed.
        chapter("old", 1, 50);
        assert_eq!(trim_reading_cache(&dir, 1), (0, 0));
        assert!(dir.join("cache/old/keep").exists() && dir.join("cache/.kept-v1").exists());
        // Read online since: "aaa" chapters 1–4 (1 opened longest ago); 3 is where it was left.
        for (order, age) in [(1, 40), (2, 30), (3, 35), (4, 10)] {
            chapter("aaa", order, age);
        }
        std::fs::write(dir.join("cache/aaa").join(ONLINE), b"").unwrap();
        // Downloaded (and read too), and one put there some other way: neither is trimmed.
        chapter("dl", 1, 60);
        mark_kept(&dir, "dl");
        std::fs::write(dir.join("cache/dl").join(ONLINE), b"").unwrap();
        chapter("other", 1, 70);
        last_ep_store(&dir, "aaa").save(3, 0, "").unwrap();
        assert_eq!(trim_reading_cache(&dir, 0), (0, 0), "no limit");
        assert_eq!(trim_reading_cache(&dir, 3000), (0, 0), "within it");
        // Over 2000: down to 1500, oldest first, sparing chapter 3 and the downloads.
        assert_eq!(trim_reading_cache(&dir, 2000), (2, 2000));
        let left = |id: &str| {
            let mut v: Vec<String> = std::fs::read_dir(dir.join("cache").join(id))
                .unwrap()
                .flatten()
                .map(|e| e.file_name().into_string().unwrap())
                .collect();
            v.sort();
            v
        };
        assert_eq!(left("aaa"), ["3", "4", "online"]);
        assert_eq!(left("dl"), ["1", "keep", "online"]);
        assert_eq!(left("other"), ["1"]);
        assert_eq!(left("old"), ["1", "keep"]);
        let c = cached(&dir);
        assert_eq!(c.iter().filter(|c| c.kept).count(), 2);
        // Opening a chapter makes it the newest.
        chapter("aaa", 5, 1);
        touch_chapter(&dir, "aaa", 4);
        last_ep_store(&dir, "aaa").save(5, 0, "").unwrap();
        assert_eq!(trim_reading_cache(&dir, 1500), (1, 1000));
        assert_eq!(left("aaa"), ["4", "5", "online"]);
        assert!(is_kept(&dir, "dl") && !is_kept(&dir, "aaa"));
        // The choice in 设置.
        assert_eq!(CACHE_LIMITS[cache_limit(&dir)].0, "1g");
        set_cache_limit(&dir, 3).unwrap();
        assert_eq!(CACHE_LIMITS[cache_limit(&dir)].2, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_and_aliases() {
        let mut n = Net::default();
        set_net(&mut n, "ip", "2").unwrap();
        assert_eq!(n.ip.unwrap().to_string(), pica::LINES[1]);
        set_net(&mut n, "ip", "off").unwrap();
        assert!(n.ip.is_none());
        assert!(set_net(&mut n, "proxy", "ftp://x").is_err());
        set_net(&mut n, "proxy", "socks5://192.168.15.201:1080").unwrap();
        set_net(&mut n, "quality", "high").unwrap();
        assert!(set_net(&mut n, "quality", "best").is_err());
        let dir = std::env::temp_dir().join(format!("kpw6-pica-net-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        save(&dir.join("net.conf"), &net_text(&n)).unwrap();
        let back = load_net_file(&dir);
        assert_eq!(
            (back.proxy, back.quality, back.ip, back.api.as_str()),
            (n.proxy.clone(), n.quality.clone(), None, pica::API)
        );
        assert!(!net_text(&n).contains("api="));
        // Another server stays in net.conf when a setting is changed from the settings screen.
        set_net(&mut n, "api", "http://127.0.0.1:8765").unwrap();
        save(&dir.join("net.conf"), &net_text(&n)).unwrap();
        cycle_net(&dir, "quality").unwrap();
        let back = load_net_file(&dir);
        assert_eq!((back.api.as_str(), back.quality.as_str()), ("http://127.0.0.1:8765/", "medium"));
        save(&dir.join("list.txt"), "aaaaaaaaaaaaaaaaaaaaaaaa\tA\nbbbbbbbbbbbbbbbbbbbbbbbb\tB\n").unwrap();
        assert_eq!(resolve_comic(&dir, "2").unwrap(), "bbbbbbbbbbbbbbbbbbbbbbbb");
        assert!(resolve_comic(&dir, "3").is_err());
        assert_eq!(resolve_comic(&dir, "cccccccccccccccccccccccc").unwrap(), "cccccccccccccccccccccccc");
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((ext_of("A.PNG"), ext_of("x.jpeg"), ext_of("noext")), ("png", "jpg", "jpg"));
        // Stale temp files of dead processes go; our own and live ones stay.
        let d = std::env::temp_dir().join(format!("kpw6-pica-tmp-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let mine = format!(".0001.jpg.{}.tmp", std::process::id());
        for f in [".0002.jpg.999999999.tmp", mine.as_str(), ".0003.jpg.1.tmp", "0004.jpg"] {
            std::fs::write(d.join(f), b"x").unwrap();
        }
        clean_stale_tmp(&d);
        let mut left: Vec<String> =
            std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, [mine.as_str(), ".0003.jpg.1.tmp", "0004.jpg"], "pid 1 is alive");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
