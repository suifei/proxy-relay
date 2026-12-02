// proxy-relay：本地 HTTP/CONNECT 中转代理，带 ZeroOmega(SwitchyOmega) 路由规则
//
// 行为：
//   * 监听 LISTEN_HOST:LISTEN_PORT（可被 CLI --listen ip:port 覆盖）
//   * 收到请求后按路由规则决定去向：
//       - PROXY 命中 → 走 .env 的 UPSTREAM_PROXY（注入 Basic 认证，同旧版）
//       - direct 命中 / 默认 → 直连目标
//       - BLACKHOLE 或未知 profile → 直接断开
//       - PROXY profile 的 bypassList（含 <local>/内网网段）命中 → 降级为直连
//   * 规则未配置（ROUTING_FILE 缺失）→ 全部走上游（等价旧版纯中转）
//
// .env：UPSTREAM_PROXY=http://user:pass@host:port（必需）
//       LISTEN_HOST / LISTEN_PORT（默认 127.0.0.1:9077）
//       ROUTING_FILE=/path/ZeroOmegaOptions.json（可选）
// CLI：--routing <file> | --listen <ip:port> | -h
//
// 编译（无依赖）：rustc -O proxy_relay.rs -o proxy-relay

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

// ---------------------------------------------------------------- base64
const B64CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64enc(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64CHARS[(n >> 18) as usize] as char);
        out.push(B64CHARS[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { B64CHARS[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64CHARS[n as usize & 63] as char } else { '=' });
    }
    out
}

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------- dotenv
fn load_dotenv() {
    let Ok(text) = fs::read_to_string(".env") else { return };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else { continue };
        let mut v = v.trim().to_string();
        if v.len() >= 2 {
            let q = v.as_bytes();
            if (q[0] == b'"' && q[q.len() - 1] == b'"') || (q[0] == b'\'' && q[q.len() - 1] == b'\'') {
                v = v[1..v.len() - 1].to_string();
            }
        }
        let k = k.trim();
        if !k.is_empty() && env::var_os(k).is_none() {
            env::set_var(k, v);
        }
    }
}

// ---------------------------------------------------------------- mini JSON
#[derive(Debug, Clone)]
enum J {
    Null,
    Bool,
    Num,
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl J {
    fn get(&self, k: &str) -> Option<&J> {
        if let J::Obj(m) = self {
            m.iter().find(|(kk, _)| kk == k).map(|(_, v)| v)
        } else {
            None
        }
    }
    fn arr(&self) -> &[J] {
        if let J::Arr(a) = self { a } else { &[] }
    }
    fn as_str(&self) -> Option<&str> {
        if let J::Str(s) = self { Some(s) } else { None }
    }
}

struct P<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> P<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }
    fn expect(&mut self, c: u8) -> Result<(), String> {
        if self.peek() == Some(c) {
            self.i += 1;
            Ok(())
        } else {
            Err(format!("expected '{}' at byte {}", c as char, self.i))
        }
    }
    fn lit(&mut self, word: &str, v: J) -> Result<J, String> {
        if self.b[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(v)
        } else {
            Err(format!("bad literal at byte {}", self.i))
        }
    }
    fn value(&mut self) -> Result<J, String> {
        self.ws();
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(J::Str(self.string()?)),
            Some(b't') => self.lit("true", J::Bool),
            Some(b'f') => self.lit("false", J::Bool),
            Some(b'n') => self.lit("null", J::Null),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number(),
            _ => Err(format!("unexpected byte at {}", self.i)),
        }
    }
    fn object(&mut self) -> Result<J, String> {
        self.expect(b'{')?;
        let mut m = Vec::new();
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(J::Obj(m));
        }
        loop {
            self.ws();
            let k = self.string()?;
            self.ws();
            self.expect(b':')?;
            let v = self.value()?;
            m.push((k, v));
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(J::Obj(m));
                }
                _ => return Err(format!("bad object at byte {}", self.i)),
            }
        }
    }
    fn array(&mut self) -> Result<J, String> {
        self.expect(b'[')?;
        let mut a = Vec::new();
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(J::Arr(a));
        }
        loop {
            let v = self.value()?;
            a.push(v);
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(J::Arr(a));
                }
                _ => return Err(format!("bad array at byte {}", self.i)),
            }
        }
    }
    fn number(&mut self) -> Result<J, String> {
        let start = self.i;
        while self.i < self.b.len() && matches!(self.b[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
            self.i += 1;
        }
        let s = std::str::from_utf8(&self.b[start..self.i]).map_err(|_| "bad number")?;
        s.parse::<f64>().map(|_| J::Num).map_err(|_| format!("bad number '{s}'"))
    }
    fn string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = Vec::new();
        loop {
            let c = *self.b.get(self.i).ok_or("unterminated string")?;
            self.i += 1;
            match c {
                b'"' => return Ok(String::from_utf8_lossy(&out).into_owned()),
                b'\\' => {
                    let e = *self.b.get(self.i).ok_or("bad escape")?;
                    self.i += 1;
                    match e {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'u' => {
                            let cp = self.hex4()?;
                            let ch = if (0xD800..0xDC00).contains(&cp) {
                                // 尝试合并代理对
                                if self.b[self.i..].starts_with(b"\\u") {
                                    self.i += 2;
                                    let lo = self.hex4()?;
                                    char::from_u32(0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00))
                                } else {
                                    None
                                }
                            } else {
                                char::from_u32(cp)
                            };
                            match ch {
                                Some(ch) => out.extend_from_slice(ch.encode_utf8(&mut [0u8; 4]).as_bytes()),
                                None => out.push(b'?'),
                            }
                        }
                        other => out.push(other),
                    }
                }
                other => out.push(other),
            }
        }
    }
    fn hex4(&mut self) -> Result<u32, String> {
        if self.i + 4 > self.b.len() {
            return Err("bad \\u".into());
        }
        let s = std::str::from_utf8(&self.b[self.i..self.i + 4]).map_err(|_| "bad \\u")?;
        self.i += 4;
        u32::from_str_radix(s, 16).map_err(|_| "bad \\u".to_string())
    }
}

// ---------------------------------------------------------------- 路由引擎
#[derive(Debug, Clone, Copy)]
struct Cidr {
    bytes: [u8; 16],
    v6: bool,
    prefix: u8,
}

#[derive(Debug, Clone)]
enum Cond {
    Local,                       // <local>
    Cidr(Cidr),                  // 10.0.0.0/8、::1/128、裸 IP
    Suffix(String),              // .google.com（含裸域）
    Glob(String),                // 含 */? 的通配符，或精确域名
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Direct,
    Upstream,
    Blackhole,
}

#[derive(Debug, Clone)]
struct Router {
    rules: Vec<(Cond, Action)>,
    bypass: Vec<Cond>, // +PROXY.bypassList
    default: Action,
}

fn ip_bytes(ip: &IpAddr) -> ([u8; 16], bool) {
    match ip {
        IpAddr::V4(v4) => {
            let mut b = [0u8; 16];
            b[..4].copy_from_slice(&v4.octets());
            (b, false)
        }
        IpAddr::V6(v6) => (v6.octets(), true),
    }
}

fn parse_cidr(p: &str) -> Option<Cidr> {
    let (a, m) = p.split_once('/')?;
    let ip: IpAddr = a.parse().ok()?;
    let prefix: u8 = m.parse().ok()?;
    let (bytes, v6) = ip_bytes(&ip);
    if prefix > if v6 { 128 } else { 32 } {
        return None;
    }
    Some(Cidr { bytes, v6, prefix })
}

fn cidr_hit(c: &Cidr, ip: &IpAddr) -> bool {
    let (bytes, v6) = ip_bytes(ip);
    if v6 != c.v6 {
        return false;
    }
    let prefix = c.prefix as usize;
    let full = prefix / 8;
    let rem = prefix % 8;
    let n = if v6 { 16 } else { 4 };
    for i in 0..full.min(n) {
        if bytes[i] != c.bytes[i] {
            return false;
        }
    }
    if rem > 0 && full < n {
        let mask = 0xFFu8 << (8 - rem);
        if (bytes[full] & mask) != (c.bytes[full] & mask) {
            return false;
        }
    }
    true
}

/// SwitchyOmega 风格 host 通配符：* 任意串，? 单字符（小写比较）
fn glob_match(pat: &str, s: &str) -> bool {
    let (pb, sb) = (pat.as_bytes(), s.as_bytes());
    let (mut pi, mut si) = (0usize, 0usize);
    let (mut star, mut star_si) = (usize::MAX, 0usize);
    while si < sb.len() {
        if pi < pb.len() {
            let pc = pb[pi];
            if pc == b'*' {
                star = pi;
                star_si = si;
                pi += 1;
                continue;
            }
            if pc == b'?' || pc == sb[si] {
                pi += 1;
                si += 1;
                continue;
            }
        }
        if star != usize::MAX {
            star_si += 1;
            si = star_si;
            pi = star + 1;
            continue;
        }
        return false;
    }
    while pi < pb.len() && pb[pi] == b'*' {
        pi += 1;
    }
    pi == pb.len()
}

fn is_local_host(host: &str) -> bool {
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".test")
        || host.ends_with(".internal")
    {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        Ok(IpAddr::V6(v6)) => {
            let o = v6.octets();
            v6.is_loopback() || (o[0] & 0xFE) == 0xFC || (o[0] == 0xFE && (o[1] & 0xC0) == 0x80)
        }
        Err(_) => false,
    }
}

fn parse_cond(ct: &str, raw: &str) -> Option<Cond> {
    if ct != "HostWildcardCondition" && ct != "BypassCondition" && ct != "HostSuffixCondition" {
        return None; // 暂不支持的类型（Scheme/URL/正则）视为不匹配
    }
    let p = raw.trim().to_lowercase();
    if p.is_empty() {
        return None;
    }
    if ct == "HostSuffixCondition" {
        return Some(Cond::Suffix(p.trim_start_matches('.').to_string()));
    }
    let p = p.trim_matches(['[', ']'].as_slice()).to_string(); // [::1] 去括号
    if p == "<local>" {
        return Some(Cond::Local);
    }
    if let Some(c) = parse_cidr(&p) {
        return Some(Cond::Cidr(c));
    }
    if let Ok(ip) = p.parse::<IpAddr>() {
        let (bytes, v6) = ip_bytes(&ip);
        return Some(Cond::Cidr(Cidr { bytes, v6, prefix: if v6 { 128 } else { 32 } }));
    }
    if p.starts_with('.') {
        return Some(Cond::Suffix(p[1..].to_string()));
    }
    Some(Cond::Glob(p))
}

fn cond_match(c: &Cond, host: &str) -> bool {
    match c {
        Cond::Local => is_local_host(host),
        Cond::Cidr(n) => match host.parse::<IpAddr>() {
            Ok(ip) => cidr_hit(n, &ip),
            Err(_) => false,
        },
        Cond::Suffix(d) => host == d.as_str() || host.strip_suffix(d.as_str()).is_some_and(|r| r.ends_with('.')),
        Cond::Glob(p) => glob_match(p, host),
    }
}

impl Router {
    fn load(path: &str) -> Result<Router, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("读取 {path} 失败: {e}"))?;
        let root = P { b: text.as_bytes(), i: 0 }.value()?;
        let sw = root.get("+SWITCH").ok_or("+SWITCH 缺失")?;
        let mut rules = Vec::new();
        for r in sw.get("rules").map(|v| v.arr()).unwrap_or(&[]) {
            let (Some(cond), Some(name)) = (r.get("condition"), r.get("profileName").and_then(|v| v.as_str())) else { continue };
            let (Some(ct), Some(pat)) = (cond.get("conditionType").and_then(|v| v.as_str()), cond.get("pattern").and_then(|v| v.as_str())) else { continue };
            let Some(c) = parse_cond(ct, pat) else { continue };
            rules.push((c, map_profile(name)));
        }
        let default = map_profile(sw.get("defaultProfileName").and_then(|v| v.as_str()).unwrap_or("direct"));
        let mut bypass = Vec::new();
        if let Some(list) = root.get("+PROXY").and_then(|p| p.get("bypassList")) {
            for b in list.arr() {
                if let (Some(ct), Some(pat)) = (b.get("conditionType").and_then(|v| v.as_str()), b.get("pattern").and_then(|v| v.as_str())) {
                    if let Some(c) = parse_cond(ct, pat) {
                        bypass.push(c);
                    }
                }
            }
        }
        Ok(Router { rules, bypass, default })
    }

    fn decide(&self, host: &str) -> Action {
        for (c, a) in &self.rules {
            if cond_match(c, host) {
                return self.adjust(*a, host);
            }
        }
        self.adjust(self.default, host)
    }

    /// PROXY 命中但主机在其 bypassList（内网等）→ 直连
    fn adjust(&self, a: Action, host: &str) -> Action {
        if a == Action::Upstream && self.bypass.iter().any(|c| cond_match(c, host)) {
            Action::Direct
        } else {
            a
        }
    }
}

fn map_profile(name: &str) -> Action {
    if name.eq_ignore_ascii_case("direct") {
        Action::Direct
    } else if name.eq_ignore_ascii_case("proxy") {
        Action::Upstream
    } else {
        Action::Blackhole // BLACKHOLE 及任何未知出口
    }
}

// ---------------------------------------------------------------- 工具函数
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// "host[:port]"（含 [IPv6]）→ (host小写保留括号形态, port)。colons>1 视为无端口 IPv6。
fn split_hostport(s: &str, default_port: u16) -> (String, u16) {
    let s = s.trim();
    if s.starts_with('[') {
        if let Some(e) = s.find(']') {
            let host = s[..e + 1].to_lowercase();
            let port = s[e + 1..].trim_start_matches(':').parse().unwrap_or(default_port);
            return (host, port);
        }
    }
    if s.matches(':').count() > 1 {
        return (s.to_lowercase(), default_port); // 裸 IPv6
    }
    match s.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_lowercase(), p.parse().unwrap()),
        _ => (s.to_lowercase(), default_port),
    }
}

struct Url {
    scheme: String,
    host: String, // 带括号形态（IPv6）
    port: u16,
    path: String,
}

fn parse_abs_url(target: &str) -> Option<Url> {
    let (scheme, rest) = target.split_once("://")?;
    let scheme = scheme.to_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let authority = match authority.rfind('@') {
        Some(i) => &authority[i + 1..],
        None => authority,
    };
    let (host, port) = split_hostport(authority, if scheme == "https" { 443 } else { 80 });
    Some(Url { scheme, host, port, path: path.to_string() })
}

fn header_value(lines: &[&[u8]], name: &[u8]) -> Option<Vec<u8>> {
    for ln in lines.iter().skip(1) {
        let lower = ln.to_ascii_lowercase();
        if lower.starts_with(name) && ln.len() > name.len() && ln[name.len()] == b':' {
            return Some(ln[name.len() + 1..].to_vec());
        }
    }
    None
}

// ---------------------------------------------------------------- 转发核心
fn copy_dir(mut src: &TcpStream, mut dst: &TcpStream) {
    let mut buf = vec![0u8; 65536];
    loop {
        match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if dst.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(e) => {
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break; // 超时或错误 → 结束本方向
            }
        }
    }
}

/// 双向管道：任一方向结束即整体关闭（60s 空闲断开，与旧版一致）
fn pipe(a: &TcpStream, b: &TcpStream) -> io::Result<()> {
    let idle = Duration::from_secs(60);
    let _ = a.set_read_timeout(Some(idle));
    let _ = b.set_read_timeout(Some(idle));
    let (a1, b1) = (a.try_clone()?, b.try_clone()?);
    let (a2, b2) = (a.try_clone()?, b.try_clone()?);
    let (tx, rx) = mpsc::channel::<()>();
    let t1 = tx.clone();
    thread::spawn(move || {
        copy_dir(&a1, &b1);
        let _ = a1.shutdown(Shutdown::Both);
        let _ = b1.shutdown(Shutdown::Both);
        let _ = t1.send(());
    });
    let t2 = tx.clone();
    thread::spawn(move || {
        copy_dir(&b2, &a2);
        let _ = a2.shutdown(Shutdown::Both);
        let _ = b2.shutdown(Shutdown::Both);
        let _ = t2.send(());
    });
    drop(tx);
    let _ = rx.recv();
    Ok(())
}

struct Upstream {
    host: String,
    port: u16,
    auth_line: Vec<u8>,
}

struct Server {
    up: Upstream,
    route: Option<Router>,
    listen_port: u16,
}

/// 头重建：替换/插入 Proxy-Authorization（None=原样转发，只清理空行与结尾处理由调用方控制）
fn rewrite_head(head: &[u8], boundary: usize, auth: Option<&[u8]>) -> (Vec<u8>, Vec<u8>) {
    let (hdr_block, leftover) = head.split_at(boundary + 4);
    let mut out: Vec<u8> = Vec::with_capacity(head.len() + 64);
    {
        let mut it = hdr_block.split(|c| *c == b'\n').map(|ln| ln.strip_suffix(b"\r".as_slice()).unwrap_or(ln));
        let first = it.next().unwrap_or(b"");
        out.extend_from_slice(first);
        out.extend_from_slice(b"\r\n");
        let insert_at = out.len();
        let mut has_auth = false;
        for ln in it {
            if ln.is_empty() {
                continue;
            }
            if ln.to_ascii_lowercase().starts_with(b"proxy-authorization:") {
                if let Some(a) = auth {
                    out.extend_from_slice(a);
                }
                has_auth = auth.is_some();
            } else {
                out.extend_from_slice(ln);
            }
            out.extend_from_slice(b"\r\n");
        }
        if let Some(a) = auth {
            if !has_auth {
                let mut inject = a.to_vec();
                inject.extend_from_slice(b"\r\n");
                out.splice(insert_at..insert_at, inject);
            }
        }
        out.extend_from_slice(b"\r\n"); // 头块结束
    }
    (out, leftover.to_vec())
}

fn resolve_first(host_display: &str, port: u16) -> Option<std::net::SocketAddr> {
    let bare = host_display.trim_start_matches(['[']).trim_end_matches([']']);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return Some(std::net::SocketAddr::new(ip, port));
    }
    (bare, port).to_socket_addrs().ok()?.next()
}

fn via_upstream(client: &mut TcpStream, up: &Upstream, head: &[u8], boundary: usize, method: &str) -> io::Result<()> {
    let addr = resolve_first(&up.host, up.port).ok_or_else(|| io::Error::other("upstream resolve failed"))?;
    let mut upstream = TcpStream::connect_timeout(&addr, Duration::from_secs(15))?;
    let (mut out, leftover) = rewrite_head(head, boundary, Some(&up.auth_line));
    out.extend_from_slice(&leftover);
    upstream.write_all(&out)?;

    if method == "CONNECT" {
        let mut resp: Vec<u8> = Vec::with_capacity(256);
        let mut buf = vec![0u8; 65536];
        upstream.set_read_timeout(Some(Duration::from_secs(15)))?;
        while find(&resp, b"\r\n\r\n").is_none() {
            match upstream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => resp.extend_from_slice(&buf[..n]),
            }
        }
        client.write_all(&resp)?;
        let status_line_end = find(&resp, b"\r\n").map(|i| i + 2).unwrap_or(resp.len());
        if find(&resp[..status_line_end], b" 200 ").is_none() {
            return Ok(());
        }
    }
    pipe(client, &upstream)
}

fn via_direct(client: &mut TcpStream, host_display: &str, port: u16, head: &[u8], boundary: usize, method: &str, url: Option<&Url>) -> io::Result<()> {
    let addr = resolve_first(host_display, port).ok_or_else(|| io::Error::other("target resolve failed"))?;
    let mut target = TcpStream::connect_timeout(&addr, Duration::from_secs(15))?;
    if method == "CONNECT" || url.map(|u| u.scheme == "https").unwrap_or(false) {
        // 隧道型：直连成功即回 200
        client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
    } else {
        // 绝对 URI → origin-form，不注入任何认证头
        let (mut out, leftover) = rewrite_head(head, boundary, None);
        if let Some(u) = url {
            let fl_end = find(head, b"\r\n").unwrap_or(head.len());
            let first_line = &head[..fl_end];
            let sp = first_line.iter().position(|&c| c == b' ').unwrap_or(0);
            let method = &first_line[..sp];
            let version = first_line.iter().rev().copied().take_while(|&c| c != b' ').collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>();
            let path = if u.path.starts_with('/') { u.path.as_str() } else { "/" };
            let mut newline = method.to_vec();
            newline.extend_from_slice(b" ");
            newline.extend_from_slice(path.as_bytes());
            newline.extend_from_slice(b" ");
            newline.extend_from_slice(&version);
            newline.extend_from_slice(b"\r\n");
            out.splice(0..fl_end + 2, newline); // 替换整行（含 CRLF）
        }
        out.extend_from_slice(&leftover);
        target.write_all(&out)?;
    }
    pipe(client, &target)
}

fn handle(mut client: TcpStream, s: &Server) -> io::Result<()> {
    let mut head: Vec<u8> = Vec::with_capacity(4096);
    let mut buf = vec![0u8; 65536];
    let boundary = loop {
        let n = client.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        head.extend_from_slice(&buf[..n]);
        if let Some(p) = find(&head, b"\r\n\r\n") {
            break p;
        }
        if head.len() > 1 << 20 {
            return Ok(());
        }
    };

    let first_line_end = find(&head, b"\r\n").unwrap_or(head.len());
    let first_line = head[..first_line_end].to_vec();
    let mut toks = first_line.split(|&c| c == b' ');
    let method = String::from_utf8_lossy(toks.next().unwrap_or(b"")).to_ascii_uppercase();
    let target = String::from_utf8_lossy(toks.next().unwrap_or(b"")).to_string();

    // 决定路由目标 host
    let (host, port, url) = if method == "CONNECT" {
        let (h, p) = split_hostport(&target, 443);
        (h, p, None)
    } else if let Some(u) = parse_abs_url(&target) {
        (u.host.clone(), u.port, Some(u))
    } else {
        // origin-form：用 Host 头定位（旧版行为=必走上游；有路由时仍按 host 判定）
        let lines: Vec<&[u8]> = head.split(|c| *c == b'\n').map(|ln| ln.strip_suffix(b"\r".as_slice()).unwrap_or(ln)).collect();
        let hv = header_value(&lines, b"host")
            .map(|v| String::from_utf8_lossy(&v).trim().to_string())
            .unwrap_or_default();
        let (h, p) = split_hostport(&hv, 80);
        (h, p, None)
    };

    let action = match &s.route {
        Some(r) => r.decide(&host),
        None => Action::Upstream, // 无路由配置 → 全走上游（纯中转旧语义）
    };

    match action {
        Action::Blackhole => Ok(()),
        Action::Upstream => via_upstream(&mut client, &s.up, &head, boundary, &method),
        Action::Direct => {
            // 防自连成环：目标是本服务监听端口且是本机地址 → 直接断开
            if port == s.listen_port && is_local_host(&host) {
                return Ok(());
            }
            via_direct(&mut client, &host, port, &head, boundary, &method, url.as_ref())
        }
    }
}

// ---------------------------------------------------------------- main
fn parse_upstream() -> Upstream {
    let up = env::var("UPSTREAM_PROXY").expect("UPSTREAM_PROXY missing (in .env or environment)");
    let rest = up.split_once("://").map(|(_, r)| r).unwrap_or(&up);
    let authority = rest.split('/').next().unwrap_or("");
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(i) => (&authority[..i], &authority[i + 1..]),
        None => ("", authority),
    };
    let (user, pass) = match userinfo.find(':') {
        Some(i) => (pct_decode(&userinfo[..i]), pct_decode(&userinfo[i + 1..])),
        None => (pct_decode(userinfo), String::new()),
    };
    let (h, p) = match hostport.rsplit_once(':') {
        Some((hh, pp)) if pp.parse::<u16>().is_ok() => (hh, pp.parse::<u16>().unwrap()),
        _ => (hostport, 80u16),
    };
    let token = b64enc(format!("{user}:{pass}").as_bytes());
    Upstream { host: h.to_string(), port: p, auth_line: format!("Proxy-Authorization: Basic {token}").into_bytes() }
}

fn parse_listen_arg(s: &str) -> (String, u16) {
    let (h, p) = split_hostport(s, 0);
    if p == 0 {
        panic!("bad --listen '{}' (want ip:port)", s);
    }
    (h, p)
}

fn main() {
    let mut cli_routing: Option<String> = None;
    let mut cli_listen: Option<(String, u16)> = None;
    {
        let args: Vec<String> = env::args().collect();
        let mut i = 1;
        while i < args.len() {
            let (flag, inline) = match args[i].split_once('=') {
                Some((f, v)) if args[i].starts_with("--") => (f.to_string(), Some(v.to_string())),
                _ => (args[i].clone(), None),
            };
            let next = |i: &mut usize| -> String {
                *i += 1;
                args.get(*i).cloned().unwrap_or_else(|| usage_exit())
            };
            match flag.as_str() {
                "-h" | "--help" => usage_exit(),
                "-r" | "--routing" => cli_routing = Some(inline.unwrap_or_else(|| next(&mut i))),
                "-l" | "--listen" => cli_listen = Some(parse_listen_arg(&inline.unwrap_or_else(|| next(&mut i)))),
                other => {
                    eprintln!("未知参数: {other}");
                    usage_exit();
                }
            }
            i += 1;
        }
    }

    load_dotenv();

    let (listen_host, listen_port) = match cli_listen {
        Some(lp) => lp,
        None => {
            let h = env::var("LISTEN_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
            let h = if h == "::" || h.is_empty() { "0.0.0.0".to_string() } else { h };
            let p: u16 = env::var("LISTEN_PORT").unwrap_or_else(|_| "9077".to_string()).parse().expect("bad LISTEN_PORT");
            (h, p)
        }
    };

    let up = parse_upstream();
    let routing_path = cli_routing.or_else(|| env::var("ROUTING_FILE").ok());
    let route = match &routing_path {
        Some(p) => match Router::load(p) {
            Ok(r) => {
                println!("routing: {} 条规则（默认 {}），文件 {p}", r.rules.len(), match r.default {
                    Action::Direct => "direct",
                    Action::Upstream => "proxy",
                    Action::Blackhole => "blackhole",
                });
                Some(r)
            }
            Err(e) => {
                eprintln!("routing: 加载失败 {e}（退回全上游中转）");
                None
            }
        },
        None => {
            println!("routing: 未配置，全部走上游");
            None
        }
    };

    let listener = TcpListener::bind((listen_host.as_str(), listen_port)).expect("bind failed");
    println!("relay listening on {listen_host}:{listen_port} -> upstream {}:{}", up.host, up.port);
    let _ = io::stdout().flush();

    let server = std::sync::Arc::new(Server { up, route, listen_port });
    for inc in listener.incoming() {
        let Ok(client) = inc else { continue };
        let server = server.clone();
        let _ = thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                let _ = handle(client, &server);
            });
    }
}

fn usage_exit() -> ! {
    println!(
        "proxy-relay — 本地 HTTP/CONNECT 中转 + ZeroOmega 路由\n\
         \n\
         用法: proxy-relay [-r|--routing FILE] [-l|--listen IP:PORT]\n\
         \n\
         配置（.env，CLI 优先）：\n\
         \x20 UPSTREAM_PROXY=http://user:pass@host:port   上游出口（PROXY 规则命中时使用）\n\
         \x20 LISTEN_HOST / LISTEN_PORT                  监听地址，默认 127.0.0.1:9077\n\
         \x20 ROUTING_FILE=ZeroOmegaOptions.json         路由规则（缺省=全走上游）\n\
         \n\
         规则动作为 direct / PROXY / BLACKHOLE；PROXY 的 bypassList 与 <local> 自动直连。"
    );
    std::process::exit(0);
}
