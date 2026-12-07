//! Signed, offline replacement of a stopped TUN runtime. SCM only ever points
//! at a complete, protected slot. The preceding binary supervises its successor.
use crate::{identity, install, paths, record};
use anyhow::{Context, ensure};
use mirage_ipc::{
    atomic,
    service::EXE_NAME,
    update::{COMPONENT_VERSION, Manifest, PAYLOAD_FILES},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::windows::{fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{ChildStdin, Command, Stdio},
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::HANDLE, Security::RevertToSelf, System::Pipes::ImpersonateNamedPipeClient,
};

mod scm;

pub(crate) const REFRESH_HOME: &str = "refresh-service-geodata";

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Slot {
    Initial,
    A,
    B,
}

impl Slot {
    fn dir(self) -> io::Result<PathBuf> {
        let root = paths::install_dir()?;
        Ok(match self {
            Self::Initial => root,
            Self::A => root.join("slot-a"),
            Self::B => root.join("slot-b"),
        })
    }

    fn running() -> anyhow::Result<Self> {
        let exe = std::env::current_exe()?;
        Self::for_image(&exe.to_string_lossy())
    }

    fn for_image(image: &str) -> anyhow::Result<Self> {
        for slot in [Self::Initial, Self::A, Self::B] {
            if identity::same_path(image, &slot.dir()?.join(EXE_NAME).to_string_lossy()) {
                return Ok(slot);
            }
        }
        anyhow::bail!("服务未从受保护的安装目录启动")
    }

    fn next(self) -> Self {
        if self == Self::A { Self::B } else { Self::A }
    }
}

pub(crate) fn install_slots() -> anyhow::Result<(Option<PathBuf>, PathBuf)> {
    let current = scm::image()?
        .map(|path| Slot::for_image(path.trim_matches('"')))
        .transpose()?;
    let target = current.unwrap_or(Slot::Initial).next().dir()?;
    Ok((current.map(Slot::dir).transpose()?, target))
}

pub(crate) fn registered() -> anyhow::Result<bool> {
    Ok(scm::image()?.is_some())
}

pub(crate) fn managed_core_image(image: &str) -> io::Result<bool> {
    for slot in [Slot::Initial, Slot::A, Slot::B] {
        if identity::same_path(image, &slot.dir()?.join("mihomo.exe").to_string_lossy()) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Serialize, Deserialize)]
struct Pending {
    previous: Slot,
    next: Slot,
    revision: u32,
}

fn pending_path() -> io::Result<PathBuf> {
    Ok(paths::install_dir()?.join("pending-update.json"))
}

pub(crate) fn reset_pending() -> io::Result<()> {
    remove_if_present(&pending_path()?)
}

pub(crate) fn mutation_lock() -> io::Result<File> {
    let lock = paths::install_dir()?.with_file_name("mirage-svc.lock");
    for path in lock.ancestors() {
        install::reject_reparse(path)?;
    }
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(lock)
}

struct ClientToken;
impl Drop for ClientToken {
    fn drop(&mut self) {
        // An impersonating thread must never return to Tokio's worker pool.
        if unsafe { RevertToSelf() }.is_err() {
            std::process::abort();
        }
    }
}

fn inputs(pipe: HANDLE, bundle: &Path) -> anyhow::Result<(Manifest, Vec<File>)> {
    // The user may redirect any of these paths. All user-controlled names are
    // resolved under the authenticated pipe client's token on this thread.
    unsafe { ImpersonateNamedPipeClient(pipe) }.context("无法以连接用户身份读取更新包")?;
    let _token = ClientToken;
    let manifest = Manifest::read(bundle)?;
    ensure!(
        manifest.revision > COMPONENT_VERSION,
        "只接受更高版本的 TUN 组件"
    );
    let mut files = Vec::new();
    for name in PAYLOAD_FILES {
        files.push(mirage_ipc::update::open_bundle_file(&bundle.join(name))?);
    }
    Ok((manifest, files))
}

fn stage(folder: &Path, manifest: &Manifest, files: Vec<File>) -> anyhow::Result<()> {
    install::reject_reparse(folder)?;
    fs::create_dir_all(folder)?;
    for ((name, hash), file) in PAYLOAD_FILES.iter().zip(&manifest.hashes).zip(files) {
        let target = folder.join(Path::new(name).file_name().unwrap());
        install::reject_reparse(&target)?;
        let mut out = File::create(&target)?;
        const LIMIT: u64 = 512 * 1024 * 1024;
        ensure!(file.metadata()?.len() <= LIMIT, "更新组件过大：{name}");
        let size = io::copy(&mut file.take(LIMIT + 1), &mut out)?;
        ensure!(size <= LIMIT, "更新组件过大：{name}");
        out.sync_all()?;
        drop(out);
        ensure!(
            mirage_ipc::binary::hash_file(&target)? == *hash,
            "更新组件 SHA256 不匹配：{name}"
        );
    }
    Ok(())
}

pub(crate) fn prepare(raw_pipe: usize) -> anyhow::Result<ChildStdin> {
    let lock = mutation_lock().context("已有服务维护操作正在运行")?;
    let current = Slot::running()?;
    let next = current.next();
    let registered = record::load()?;
    let bundle = Path::new(&registered.client_exe)
        .parent()
        .context("无效的安装路径")?;
    let (manifest, files) = inputs(HANDLE(raw_pipe as _), bundle)?;
    stage(&next.dir()?, &manifest, files)?;
    // Exercise Windows' image loader and validate the new binary's own pinned
    // core and component revision before changing the service registration.
    let output = Command::new(next.dir()?.join(EXE_NAME))
        .arg("inspect-installed")
        .current_dir(next.dir()?)
        .creation_flags(0x08000000)
        .output()?;
    ensure!(
        output.status.success()
            && String::from_utf8_lossy(&output.stdout).trim() == manifest.revision.to_string(),
        "新服务自检失败，或组件版本与签名清单不一致"
    );
    let pending = Pending {
        previous: current,
        next,
        revision: manifest.revision,
    };
    atomic::write(&pending_path()?, &serde_json::to_vec(&pending)?)?;
    record::update_error("")?;
    // The inherited handle keeps the same exclusive maintenance lock until
    // restart/rollback finishes, including after this service process exits.
    let child = Command::new(std::env::current_exe()?)
        .arg("activate-update")
        .current_dir(current.dir()?)
        .creation_flags(0x08000000)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(lock)
        .spawn()?;
    child.stdin.context("无法启动服务更新任务")
}

/// After a reboot SCM may already point at the new slot. A live supervisor owns
/// the lock; otherwise the booting service is responsible for its journal.
pub(crate) fn recover(ready: bool) -> anyhow::Result<()> {
    let path = pending_path()?;
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let _lock = match mutation_lock() {
        Ok(lock) => lock,
        Err(e) if e.raw_os_error() == Some(32) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let pending: Pending = serde_json::from_slice(&data)?;
    let current = Slot::running()?;
    if current == pending.next && ready && pending.revision == COMPONENT_VERSION {
        reset_pending()?;
        return Ok(());
    }
    scm::select(&pending.previous.dir()?.join(EXE_NAME))?;
    record::update_error("上次 TUN 更新中断，已恢复原服务配置，可重新连接")?;
    reset_pending()?;
    ensure!(
        current == pending.previous,
        "服务更新中断，下一次启动将恢复原版本"
    );
    Ok(())
}

pub(crate) fn inspect_installed() -> anyhow::Result<()> {
    Slot::running()?;
    ensure!(
        mirage_ipc::binary::hash_file(&paths::core_exe()?)? == mirage_ipc::binary::EXPECTED_SHA256,
        "内核校验失败"
    );
    println!("{COMPONENT_VERSION}");
    Ok(())
}

pub(crate) fn activate() -> anyhow::Result<()> {
    // The service closes its pipe only after sending the acknowledgement.
    let _ = io::stdin().read(&mut [0])?;
    let pending: Pending = serde_json::from_slice(&fs::read(pending_path()?)?)?;
    ensure!(Slot::running()? == pending.previous, "更新来源已变更");
    let apply = || -> anyhow::Result<()> {
        scm::select(&pending.next.dir()?.join(EXE_NAME))?;
        install::stop_service()?;
        install::start_service()?;
        wait_ready(pending.revision)
    };
    if let Err(error) = apply() {
        let rollback = || -> anyhow::Result<()> {
            scm::select(&pending.previous.dir()?.join(EXE_NAME))?;
            install::stop_service()?;
            install::start_service()?;
            wait_ready(COMPONENT_VERSION)
        };
        let message = match rollback() {
            Ok(()) => {
                reset_pending()?;
                format!("更新失败，已恢复原服务：{error:#}")
            }
            Err(other) => format!("更新失败：{error:#}；恢复服务失败：{other:#}"),
        };
        record::update_error(&message)?;
        anyhow::bail!(message);
    }
    reset_pending()?;
    Ok(())
}

pub(crate) fn wait_ready(revision: u32) -> anyhow::Result<()> {
    use windows::Win32::System::Services::{SERVICE_RUNNING, SERVICE_STOPPED};
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        match scm::state()? {
            SERVICE_RUNNING if record::revision() == Some(revision) => return Ok(()),
            SERVICE_STOPPED => anyhow::bail!("TUN 服务启动时已退出"),
            _ => std::thread::sleep(Duration::from_millis(150)),
        }
    }
    anyhow::bail!("TUN 服务未在限定时间内就绪")
}

/// A valid SCM target always has a complete set of geodata. Repeating the
/// copy after power loss or rollback is safe, and an unchanged start is cheap.
pub(crate) fn prepare_home() -> anyhow::Result<()> {
    let revision = COMPONENT_VERSION.to_string();
    let home = paths::tun_home()?;
    if home.join(REFRESH_HOME).try_exists()?
        || fs::read_to_string(home.join("service-component"))
            .ok()
            .as_deref()
            != Some(&revision)
    {
        sync_home(&Slot::running()?.dir()?, &revision)?;
    }
    Ok(())
}

pub(crate) fn sync_home(src: &Path, revision: &str) -> anyhow::Result<()> {
    let home = paths::tun_home()?;
    let stamp = home.join("service-component");
    let mut staged = Vec::new();
    let result = (|| -> anyhow::Result<()> {
        // A machine restart may have interrupted staging before the stamp changed.
        for name in &install::CORE_FILES[1..] {
            remove_if_present(&home.join(format!("{name}.update")))?;
        }
        for name in &install::CORE_FILES[1..] {
            let source = src.join(name);
            let dest = home.join(name);
            install::reject_reparse(&dest)?;
            let hash = mirage_ipc::binary::hash_file(&source)?;
            match mirage_ipc::binary::hash_file(&dest) {
                Ok(existing) if existing == hash => continue,
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            let temp = home.join(format!("{name}.update"));
            install::reject_reparse(&temp)?;
            staged.push((temp.clone(), dest));
            let mut out = File::create(&temp)?;
            io::copy(&mut File::open(source)?, &mut out)?;
            out.sync_all()?;
        }
        // Until every copy fits, the previous files and stamp remain usable by
        // older services. A power loss during the renames leaves an empty stamp.
        if !staged.is_empty() {
            atomic::write(&stamp, b"")?;
            for (temp, dest) in &staged {
                atomic::replace(temp, dest)?;
            }
        }
        if fs::read_to_string(&stamp).ok().as_deref() != Some(revision) {
            atomic::write(&stamp, revision.as_bytes())?;
        }
        Ok(remove_if_present(&home.join(REFRESH_HOME))?)
    })();
    for (temp, _) in staged {
        let _ = fs::remove_file(temp);
    }
    result
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
