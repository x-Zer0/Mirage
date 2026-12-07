//! Signed offline update manifest for the x64 Windows TUN service.
use crate::binary::{EXPECTED_SHA256, hash_file};
use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

/// Increment for changes to the privileged service, core, data or IPC contract.
pub const COMPONENT_VERSION: u32 = 2;
pub const PAYLOAD_FILES: [&str; 6] = [
    "mirage-svc.exe",
    "core/mihomo.exe",
    "core/GEOIP.metadb",
    "core/GEOSITE.dat",
    "core/GEOIP.dat",
    "core/ASN.mmdb",
];
pub const MANIFEST_FILE: &str = "tun-update.json";
pub const SIGNATURE_FILE: &str = "tun-update.sig";
const PRODUCT: &str = "Mirage/TUN/windows-x64/v1";
const PUBLIC_KEY: Option<&str> = option_env!("MIRAGE_TUN_PUBLIC_KEY");

pub fn signed_build() -> bool {
    PUBLIC_KEY.is_some()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    product: String,
    pub revision: u32,
    pub hashes: [String; PAYLOAD_FILES.len()],
}

impl Manifest {
    pub fn read(bundle: &Path) -> io::Result<Self> {
        let bytes = read_bounded(&bundle.join(MANIFEST_FILE), 4096)?;
        let signature = read_bounded(&bundle.join(SIGNATURE_FILE), 64)?;
        let key = PUBLIC_KEY.ok_or_else(|| invalid("此构建未配置 TUN 更新公钥"))?;
        let key = hex::decode(key).map_err(|_| invalid("TUN 更新公钥格式错误"))?;
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, key)
            .verify(&bytes, &signature)
            .map_err(|_| invalid("TUN 更新清单签名无效"))?;
        let manifest: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if manifest.product != PRODUCT
            || manifest.revision == 0
            || manifest.hashes.iter().any(|hash| {
                hash.len() != 64
                    || !hash
                        .bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            })
        {
            return Err(invalid("TUN 更新清单的产品、版本或 SHA256 无效"));
        }
        Ok(manifest)
    }
}

/// Packaging hashes the staged artifacts using the same file order as the service.
pub fn describe_release(bundle: &Path) -> io::Result<String> {
    let mut hashes = [const { String::new() }; PAYLOAD_FILES.len()];
    for (hash, name) in hashes.iter_mut().zip(PAYLOAD_FILES) {
        *hash = hash_file(&bundle.join(name))?;
    }
    if hashes[1] != EXPECTED_SHA256 {
        return Err(invalid("TUN 发布包中的 Mihomo 与内置 SHA256 不一致"));
    }
    serde_json::to_string(&Manifest {
        product: PRODUCT.into(),
        revision: COMPONENT_VERSION,
        hashes,
    })
    .map_err(io::Error::other)
}

/// Validate the actual bytes at their destination, including the flat layout
/// used by SCM. The manifest's paths and ordering are fixed by PAYLOAD_FILES.
pub fn verify_release_files(bundle: &Path, locate: impl Fn(&str) -> PathBuf) -> io::Result<()> {
    let manifest = Manifest::read(bundle)?;
    if manifest.revision != COMPONENT_VERSION || manifest.hashes[1] != EXPECTED_SHA256 {
        return Err(invalid("TUN 更新清单与随包组件版本不一致"));
    }
    for (hash, name) in manifest.hashes.iter().zip(PAYLOAD_FILES) {
        if hash_file(&locate(name))? != *hash {
            return Err(invalid(format!("TUN 更新文件 SHA256 不匹配：{name}")));
        }
    }
    Ok(())
}

pub fn verify_release(bundle: &Path) -> io::Result<()> {
    verify_release_files(bundle, |name| bundle.join(name))
}

fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_bundle_file(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("TUN 更新清单或签名过大"));
    }
    Ok(bytes)
}

/// Update sources may be redirected by the installation user. Limit the
/// token available to any pipe peer and validate the actual open handle.
pub fn open_bundle_file(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                FILE_SHARE_READ, FILE_TYPE_DISK, GetFileType, SECURITY_IDENTIFICATION,
            },
        };
        let file = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .security_qos_flags(SECURITY_IDENTIFICATION.0)
            .open(path)?;
        // SAFETY: file owns a valid handle for this entire call.
        if unsafe { GetFileType(HANDLE(file.as_raw_handle())) } != FILE_TYPE_DISK {
            return Err(invalid("TUN 更新包包含非磁盘文件"));
        }
        file
    };
    #[cfg(not(windows))]
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("TUN 更新包包含非普通文件"));
    }
    Ok(file)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
