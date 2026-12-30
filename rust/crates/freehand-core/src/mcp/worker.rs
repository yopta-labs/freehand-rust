//! One stdio transport per server, resolved directory and profile. CLI invocations are
//! separate processes, so an in-process pool alone would never reuse their connections.
use super::*;
use crate::config::{find_git_root, freehand_home};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::PathBuf;
use std::time::Instant;
use tokio::io::AsyncReadExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::time::{sleep, timeout};

const FLAG: &str = "--internal-mcp-worker";
const MAX_FRAME: usize = 128 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Worker {
    name: String,
    spec: McpServerConfig,
}

impl Worker {
    fn new(name: &str, spec: &McpServerConfig, lookup_only: bool) -> Result<Self> {
        let mut spec = spec.clone();
        let here = std::env::current_dir()?;
        let folder = match spec.cwd.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(path) => {
                let path = here.join(path.trim());
                match path.canonicalize() {
                    Ok(dir) => dir,
                    // A directory can disappear after launch. Still allow stopping the process
                    // or deleting its config, but never start a server in a fallback directory.
                    Err(_) if lookup_only => path
                        .ancestors()
                        .find_map(|parent| {
                            let base = parent.canonicalize().ok()?;
                            Some(base.join(path.strip_prefix(parent).ok()?))
                        })
                        .unwrap_or(path),
                    Err(e) => return Err(e).context("Invalid MCP directory"),
                }
            }
            None => find_git_root(&here).unwrap_or(here),
        };
        spec.cwd = Some(
            folder
                .to_str()
                .context("Invalid MCP directory encoding")?
                .to_owned(),
        );
        Ok(Self {
            name: name.trim().into(),
            spec,
        })
    }

    fn socket(&self) -> Result<PathBuf> {
        // Unix socket paths have a very small byte limit, even with a long or Unicode home.
        let uid = unsafe { libc::geteuid() };
        let dir = PathBuf::from(format!("/tmp/freehand-mcp-{uid}"));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e.into()),
            _ => {}
        }
        let meta = dir.symlink_metadata()?;
        if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
            bail!("Unsafe MCP runtime directory");
        }
        let mut hash = Sha256::new();
        hash.update(b"mcp-worker-v1\0");
        hash.update(
            freehand_home()
                .canonicalize()?
                .as_os_str()
                .as_encoded_bytes(),
        );
        hash.update(serde_json::to_vec(self)?);
        for value in self.spec.env.values() {
            hash.update(serde_json::to_vec(&expand_env_placeholders(value))?);
        }
        Ok(dir.join(format!("{}.sock", &hex::encode(hash.finalize())[..40])))
    }

    async fn start(&self, path: &Path) -> Result<UnixStream> {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg(FLAG)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // A bash turn ends by terminating its process group. Neither the worker nor its
        // server belongs to that group or to the session that happened to start it.
        cmd.env_remove("FREEHAND_SESSION");
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        let mut input = child.stdin.take().context("MCP worker stdin missing")?;
        input.write_all(&serde_json::to_vec(self)?).await?;
        drop(input);
        for _ in 0..250 {
            if let Some(stream) = connect(path).await? {
                tokio::spawn(async move {
                    let _ = child.wait().await;
                });
                return Ok(stream);
            }
            if child.try_wait()?.is_some() {
                bail!("MCP worker failed to start");
            }
            sleep(Duration::from_millis(20)).await;
        }
        let _ = child.kill().await;
        bail!("MCP worker startup timed out")
    }
}

async fn connect(path: &Path) -> Result<Option<UnixStream>> {
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    match UnixStream::connect(path).await {
        Ok(s) => Ok(Some(s)),
        Err(e) if matches!(e.kind(), NotFound | ConnectionRefused) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn lock_file(path: &Path, extension: &str) -> Result<fs::File> {
    Ok(fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension(extension))?)
}

async fn write_frame(stream: &mut UnixStream, msg: &impl Serialize) -> Result<()> {
    let body = serde_json::to_vec(msg)?;
    if body.len() > MAX_FRAME {
        bail!("MCP message too large");
    }
    stream.write_u32(body.len() as u32).await?;
    stream.write_all(&body).await?;
    Ok(())
}

async fn read_frame<T: serde::de::DeserializeOwned>(stream: &mut UnixStream) -> Result<T> {
    let size = stream.read_u32().await? as usize;
    if size > MAX_FRAME {
        bail!("MCP message too large");
    }
    let mut body = vec![0; size];
    stream.read_exact(&mut body).await?;
    Ok(serde_json::from_slice(&body)?)
}

#[derive(Serialize, Deserialize)]
pub(super) enum Operation {
    List,
    Call(String, Value),
    Status,
    Stop,
}

type Reply = std::result::Result<Value, String>;

pub(super) async fn invoke(
    name: &str,
    spec: &McpServerConfig,
    op: Operation,
    secs: u64,
) -> Result<Value> {
    let lookup_only = matches!(op, Operation::Status | Operation::Stop);
    let worker = Worker::new(name, spec, lookup_only)?;
    let path = worker.socket()?;
    let lease = lock_file(&path, "lease")?;
    let secs = secs.clamp(1, 86400);
    let wait = async {
        loop {
            match lease.try_lock() {
                Ok(()) => return Ok::<_, anyhow::Error>(true),
                Err(fs::TryLockError::WouldBlock) if matches!(op, Operation::Status) => {
                    return Ok(false)
                }
                Err(fs::TryLockError::WouldBlock) => sleep(Duration::from_millis(25)).await,
                Err(e) => return Err(e.into()),
            }
        }
    };
    if !timeout(Duration::from_secs(secs), wait)
        .await
        .context("MCP server busy")??
    {
        return Ok(json!({"state":"busy"}));
    }
    // Never infer a dead server from a slow reply, or replay a call after writing it.
    let mut stream = match connect(&path).await? {
        Some(s) => s,
        None if lookup_only => return Ok(json!({"state":"stopped"})),
        None => worker.start(&path).await?,
    };
    timeout(Duration::from_secs(secs + 4), async {
        write_frame(&mut stream, &(op, secs)).await?;
        let reply: Reply = read_frame(&mut stream)
            .await
            .context("MCP worker disconnected; call not repeated")?;
        reply.map_err(anyhow::Error::msg)
    })
    .await
    .context("MCP worker timed out; call not repeated")?
}

#[cfg(target_os = "linux")]
fn resident_bytes(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    stat.lines().find_map(|line| {
        let kib = line
            .strip_prefix("VmRSS:")?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?;
        kib.checked_mul(1024)
    })
}

#[cfg(target_os = "macos")]
fn resident_bytes(pid: u32) -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // PROC_PIDTASKINFO writes this exact structure; partial reads are not usable.
    unsafe {
        let read = libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        );
        (read == size).then(|| info.assume_init().pti_resident_size)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn resident_bytes(_pid: u32) -> Option<u64> {
    None
}

fn status(client: &mut Option<McpClient>, since: Instant) -> Value {
    if let Some(McpClient {
        transport: McpTransport::Stdio(s),
        ..
    }) = client
    {
        if let Some(pid) = s.child.id() {
            return json!({
                "state":"running", "pid":pid,
                "uptime_s":since.elapsed().as_secs(), "rss_bytes":resident_bytes(pid)
            });
        }
    }
    json!({"state":"stopped"})
}

async fn serve(worker: Worker) -> Result<()> {
    let path = worker.socket()?;
    let owner = lock_file(&path, "owner")?;
    owner.try_lock()?;
    let lease = lock_file(&path, "lease")?;
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    let mut client: Option<McpClient> = None;
    let idle = Duration::from_secs(worker.spec.idle_s.unwrap_or(300).clamp(1, 86400));
    let mut last = Instant::now();
    let mut since = last;
    loop {
        let remaining = idle
            .saturating_sub(last.elapsed())
            .max(Duration::from_millis(25));
        let (mut stream, _) = match timeout(remaining, listener.accept()).await {
            Ok(result) => result?,
            Err(_) if lease.try_lock().is_ok() => break,
            Err(_) => continue,
        };
        let Ok(Ok((op, secs))) = timeout(
            Duration::from_secs(5),
            read_frame::<(Operation, u64)>(&mut stream),
        )
        .await
        else {
            continue;
        };
        if let Some(McpClient {
            transport: McpTransport::Stdio(s),
            ..
        }) = &mut client
        {
            if s.child.try_wait()?.is_some() {
                client = None;
            }
        }
        let reply: Reply = match op {
            Operation::Stop => {
                if let Some(c) = client.take() {
                    c.close().await;
                }
                fs::remove_file(&path)?;
                drop(listener);
                drop(owner);
                let _ = write_frame(&mut stream, &Reply::Ok(json!({"state":"stopped"}))).await;
                return Ok(());
            }
            Operation::Status => Ok(status(&mut client, since)),
            _ => {
                let result = timeout(Duration::from_secs(secs.clamp(1, 86400)), async {
                    if client.is_none() {
                        client = Some(McpClient::connect(&worker.name, &worker.spec, secs).await?);
                        since = Instant::now();
                    }
                    let c = client.as_mut().unwrap();
                    c.timeout_s = secs;
                    match op {
                        Operation::List => Ok(serde_json::to_value(c.list_tools().await?)?),
                        Operation::Call(tool, args) => {
                            Ok(serde_json::to_value(c.call_tool(&tool, args).await?)?)
                        }
                        _ => unreachable!(),
                    }
                })
                .await
                .context("MCP request timed out")
                .and_then(|r: Result<Value>| r);
                if result.as_ref().is_err_and(|e| !e.is::<RpcError>()) {
                    if let Some(c) = client.take() {
                        c.close().await;
                    }
                }
                last = Instant::now();
                result.map_err(|e| e.to_string())
            }
        };
        let _ = timeout(Duration::from_secs(5), write_frame(&mut stream, &reply)).await;
    }
    let _ = fs::remove_file(&path);
    if let Some(c) = client {
        c.close().await;
    }
    Ok(())
}

pub fn worker_entrypoint() -> bool {
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new(FLAG)) {
        return false;
    }
    let run = || -> Result<()> {
        let worker: Worker = serde_json::from_reader(std::io::stdin().take(4 * 1024 * 1024))?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(serve(worker))
    };
    if run().is_err() {
        std::process::exit(1);
    }
    true
}
