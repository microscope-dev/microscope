//! Small, read-only LSP client. Only fixed commands found on the CLI's PATH,
//! only for an explicit navigation action in a project trusted by the controller.
use super::navigation::{project, read_text, snippet};
use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::{fs::PermissionsExt, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

type Tools = &'static [(&'static str, &'static [&'static str])];
fn language(path: &Path) -> Option<(&'static str, Tools)> {
    const TS: Tools = &[("typescript-language-server", &["--stdio"])];
    const CLANG: Tools = &[(
        "clangd",
        &[
            "--background-index=0",
            "--clang-tidy=0",
            "--enable-config=0",
        ],
    )];
    Some(match path.extension()?.to_str()? {
        "c" | "h" => ("c", CLANG),
        "cpp" | "cc" | "cxx" | "C" | "hpp" | "hxx" | "hh" | "cu" => ("cpp", CLANG),
        "rs" => ("rust", &[("rust-analyzer", &[])]),
        "go" => ("go", &[("gopls", &["serve"])]),
        "py" | "pyi" | "pyw" => (
            "python",
            &[
                ("ty", &["server"]),
                ("pyright-langserver", &["--stdio"]),
                ("basedpyright-langserver", &["--stdio"]),
                ("pylsp", &[]),
            ],
        ),
        "zig" => ("zig", &[("zls", &[])]),
        "tsx" => ("typescriptreact", TS),
        "jsx" => ("javascriptreact", TS),
        "ts" | "mts" | "cts" => ("typescript", TS),
        "js" | "mjs" | "cjs" => ("javascript", TS),
        _ => return None,
    })
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

fn uri(path: &Path) -> String {
    use std::fmt::Write as _;
    let mut value = "file://".to_owned();
    for byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/.-_~".contains(byte) {
            value.push(char::from(*byte));
        } else {
            let _ = write!(value, "%{byte:02X}");
        }
    }
    value
}

fn local(uri: &str) -> Option<PathBuf> {
    let mut bytes = uri.strip_prefix("file://")?.bytes();
    let mut value = Vec::new();
    while let Some(byte) = bytes.next() {
        value.push(if byte == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?
        } else {
            byte
        });
    }
    let path = PathBuf::from(String::from_utf8(value).ok()?);
    path.is_absolute().then_some(path)
}

#[derive(Default)]
pub(super) struct Servers(Mutex<BTreeMap<(PathBuf, PathBuf), Client>>);
impl Servers {
    pub(super) fn resolve(
        &self,
        path: &Path,
        line: u32,
        column: u32,
        references: bool,
        trusted: bool,
    ) -> Result<Value> {
        ensure!(
            path.is_absolute(),
            "Locate source before looking up a symbol"
        );
        let path = path.canonicalize()?;
        let (language, tools) = language(&path).context("No language server for this file type")?;
        let (command, args) = tools
            .iter()
            .find_map(|(name, args)| which(name).map(|p| (p, *args)))
            .with_context(|| {
                format!(
                    "{} is unavailable on PATH",
                    tools.first().map_or("Language server", |t| t.0)
                )
            })?;
        let root = project(&path)
            .or_else(|| path.parent().map(Path::to_path_buf))
            .context("No source directory")?;
        let key = (root.clone(), command.clone());
        let mut servers = self
            .0
            .try_lock()
            .map_err(|_| anyhow!("Language server busy. Try again shortly."))?;
        if !servers.contains_key(&key) {
            if !trusted {
                return Ok(json!({"trust":root,"server":command}));
            }
            if servers.len() >= 6 {
                servers.pop_first();
            }
            servers.insert(key.clone(), Client::start(&command, args, &root)?);
        }
        let client = servers.get_mut(&key).context("Server closed")?;
        let result = client.lookup(&path, language, line, column, references);
        if result.is_err() && !client.healthy {
            servers.remove(&key);
        }
        drop(servers);
        let locations = result?;
        let mut hits = Vec::new();
        let mut contents = None;
        for item in locations
            .as_array()
            .map_or_else(|| std::slice::from_ref(&locations), Vec::as_slice)
            .iter()
            .take(500)
        {
            let Some(target) = item
                .get("uri")
                .or_else(|| item.get("targetUri"))
                .and_then(Value::as_str)
                .and_then(local)
            else {
                continue;
            };
            let Some(start) = item
                .pointer("/range/start")
                .or_else(|| item.pointer("/targetSelectionRange/start"))
            else {
                continue;
            };
            let Some(row) = start
                .get("line")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n < usize::MAX)
            else {
                continue;
            };
            if contents.as_ref().is_none_or(|(path, _)| path != &target) {
                contents = Some((target.clone(), read_text(&target, 4 * 1024 * 1024)));
            }
            let text = contents
                .as_ref()
                .and_then(|(_, s)| s.as_ref()?.lines().nth(row))
                .map(snippet);
            hits.push(
                json!({"path":target,"line":row+1,"column":start.get("character"),"text":text}),
            );
        }
        Ok(json!({"hits":hits,"server":command}))
    }
}

fn frame(reader: &mut impl BufRead) -> Result<Value> {
    let mut size = None;
    let mut limited = reader.take(8192);
    loop {
        let mut header = String::new();
        ensure!(
            limited.read_line(&mut header)? > 0,
            "Language server closed"
        );
        if header.trim().is_empty() {
            break;
        }
        if let Some((key, value)) = header.split_once(':')
            && key.eq_ignore_ascii_case("content-length")
        {
            size = Some(value.trim().parse::<usize>()?);
        }
    }
    let size = size.context("Missing Content-Length")?;
    ensure!(size <= 16 * 1024 * 1024, "Language server reply too large");
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

struct Client {
    child: Child,
    writer: mpsc::SyncSender<Value>,
    replies: mpsc::Receiver<Value>,
    id: u64,
    opened: Option<String>,
    healthy: bool,
}

impl Drop for Client {
    fn drop(&mut self) {
        // Language servers may start additional workers (for example tsserver).
        if let Ok(id) = i32::try_from(self.child.id()) {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(id),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Client {
    fn start(command: &Path, args: &[&str], root: &Path) -> Result<Self> {
        let mut child = Command::new(command)
            .args(args)
            .current_dir(root)
            .process_group(0)
            .env("RUSTUP_AUTO_INSTALL", "0")
            .env("GOTOOLCHAIN", "local")
            .env("GOPROXY", "off")
            .env("CARGO_NET_OFFLINE", "true")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut stdin = child.stdin.take().context("Server stdin")?;
        let mut stdout = BufReader::new(child.stdout.take().context("Server stdout")?);
        let (writer, requests) = mpsc::sync_channel::<Value>(16);
        let (send, replies) = mpsc::sync_channel(4);
        let mut client = Self {
            child,
            writer: writer.clone(),
            replies,
            id: 0,
            opened: None,
            healthy: false,
        };
        let root_uri = uri(root);
        let folders =
            json!([{"uri":root_uri,"name":root.file_name().unwrap_or_default().to_string_lossy()}]);
        let config = match command.file_name().and_then(|s| s.to_str()) {
            Some("rust-analyzer") => {
                json!({"cargo":{"buildScripts":{"enable":false}},"procMacro":{"enable":false},"checkOnSave":false})
            }
            Some("typescript-language-server") => {
                let path = which("tsserver").and_then(|p| p.canonicalize().ok());
                json!({"tsserver":{"path":path,"disableAutomaticTypingAcquisition":true}})
            }
            _ => json!({}),
        };
        let params = json!({"processId":std::process::id(),"rootUri":root_uri,"workspaceFolders":folders,"capabilities":{"workspace":{"workspaceFolders":true},"general":{"positionEncodings":["utf-16"]}},"initializationOptions":config});
        // Neither a stuck pipe nor unsolicited progress can block a debugger request.
        std::thread::Builder::new().spawn(move || {
            for value in requests {
                let body = value.to_string();
                if write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len())
                    .and_then(|()| stdin.flush())
                    .is_err()
                {
                    break;
                }
            }
        })?;
        std::thread::Builder::new().spawn(move || {
            while let Ok(value) = frame(&mut stdout) {
                let Some(id) = value.get("id") else {
                    continue;
                };
                if let Some(method) = value.get("method").and_then(Value::as_str) {
                    let result = match method {
                        "workspace/workspaceFolders" => folders.clone(),
                        "workspace/configuration" => Value::Array(
                            value
                                .pointer("/params/items")
                                .and_then(Value::as_array)
                                .into_iter()
                                .flatten()
                                .map(|_| config.clone())
                                .collect(),
                        ),
                        "workspace/applyEdit" => json!({"applied":false}),
                        _ => Value::Null,
                    };
                    if writer
                        .try_send(json!({"jsonrpc":"2.0","id":id,"result":result}))
                        .is_err()
                    {
                        break;
                    }
                } else if send.send(value).is_err() {
                    break;
                }
            }
        })?;
        client.call("initialize", &params)?;
        client.notify("initialized", &json!({}))?;
        Ok(client)
    }
    fn notify(&self, method: &str, params: &Value) -> Result<()> {
        self.writer
            .try_send(json!({"jsonrpc":"2.0","method":method,"params":params}))
            .map_err(|_| anyhow!("Language server disconnected"))
    }
    fn call(&mut self, method: &str, params: &Value) -> Result<Value> {
        self.healthy = false;
        self.id += 1;
        self.writer
            .try_send(json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}))
            .map_err(|_| anyhow!("Language server disconnected"))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let reply = self
                .replies
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .context("Language server stopped or timed out")?;
            if reply.get("id").and_then(Value::as_u64) == Some(self.id) {
                self.healthy = true;
                ensure!(
                    reply.get("error").is_none(),
                    "Language server unavailable or indexing"
                );
                return Ok(reply.get("result").cloned().unwrap_or_default());
            }
            ensure!(Instant::now() < deadline, "Language server timed out");
        }
    }
    fn lookup(
        &mut self,
        path: &Path,
        language: &str,
        line: u32,
        column: u32,
        references: bool,
    ) -> Result<Value> {
        let uri = uri(path);
        if self.opened.as_ref() != Some(&uri) {
            let text = read_text(path, super::MAX_SOURCE).context("Cannot open source")?;
            if let Some(prev) = self.opened.take() {
                self.notify(
                    "textDocument/didClose",
                    &json!({"textDocument":{"uri":prev}}),
                )?;
            }
            self.notify(
                "textDocument/didOpen",
                &json!({"textDocument":{"uri":uri,"languageId":language,"version":1,"text":text}}),
            )?;
            self.opened = Some(uri.clone());
        }
        let params = json!({"textDocument":{"uri":uri},"position":{"line":line.saturating_sub(1),"character":column},"context":{"includeDeclaration":false}});
        if !references {
            return self.call("textDocument/definition", &params);
        }
        let mut sites = self.call("textDocument/references", &params)?;
        // tsserver includes declarations even when includeDeclaration is false.
        // Compare the returned ranges instead of guessing from the text.
        if matches!(
            language,
            "javascript" | "typescript" | "javascriptreact" | "typescriptreact"
        ) && let Some(list) = sites.as_array_mut()
            && !list.is_empty()
        {
            let targets = self.call("textDocument/definition", &params)?;
            exclude_definitions(list, &targets);
        }
        Ok(sites)
    }
}

fn exclude_definitions(list: &mut Vec<Value>, targets: &Value) {
    let definitions = targets
        .as_array()
        .map_or_else(|| std::slice::from_ref(targets), Vec::as_slice);
    list.retain(|site| {
        !definitions.iter().any(|def| {
            let uri = def.get("uri").or_else(|| def.get("targetUri"));
            let start = def
                .pointer("/range/start")
                .or_else(|| def.pointer("/targetSelectionRange/start"));
            uri.is_some()
                && start.is_some()
                && uri == site.get("uri")
                && start == site.pointer("/range/start")
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn references_exclude_only_identical_definition_sites() {
        let declaration =
            json!({"uri":"file:///file.ts","range":{"start":{"line":1,"character":5}}});
        let call = json!({"uri":"file:///file.ts","range":{"start":{"line":1,"character":9}}});
        let mut sites = vec![declaration.clone(), call.clone()];
        exclude_definitions(&mut sites, &declaration);
        assert_eq!(sites, vec![call]);
    }
    #[test]
    fn file_uri_round_trip_and_content_length_bounds() {
        let path = Path::new("/tmp/100% #/β.rs");
        assert_eq!(local(&uri(path)).as_deref(), Some(path));
        assert!(local("file://host/etc/passwd").is_none());
        assert_eq!(
            frame(&mut b"Content-Length: 2\r\n\r\n{}".as_slice()).expect("frame"),
            json!({})
        );
        assert!(frame(&mut b"Content-Length: 999999999\r\n\r\n".as_slice()).is_err());
    }
}
