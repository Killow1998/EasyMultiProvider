use axum::body::Bytes;
use emp_state::filesystem::{atomic_write_config, ensure_managed_write_path, read_file_limited};
use std::{
    fs,
    io::{self, Read},
    path::Path,
};

pub(crate) const ENTRY: &str = include_str!("../../../skills/emp-management/SKILL.md");

pub(crate) struct Asset {
    name: &'static str,
    pub(crate) mime: &'static str,
    data: Data,
}

enum Data {
    Plain(&'static [u8]),
    Gzip(&'static [u8]),
}

impl Asset {
    pub(crate) fn body(&self) -> io::Result<Bytes> {
        match self.data {
            Data::Plain(data) => Ok(Bytes::from_static(data)),
            Data::Gzip(data) => {
                let mut body = Vec::new();
                flate2::read::GzDecoder::new(data).read_to_end(&mut body)?;
                Ok(Bytes::from(body))
            }
        }
    }
}

const FILES: &[Asset] = &[
    Asset {
        name: "SKILL.md",
        mime: "text/markdown; charset=utf-8",
        data: Data::Plain(ENTRY.as_bytes()),
    },
    Asset {
        name: "references/operations.md",
        mime: "text/markdown; charset=utf-8",
        data: Data::Plain(include_bytes!(
            "../../../skills/emp-management/references/operations.md"
        )),
    },
    Asset {
        name: "references/openapi.json",
        mime: "application/json",
        data: Data::Gzip(include_bytes!(concat!(env!("OUT_DIR"), "/openapi.json.gz"))),
    },
    Asset {
        name: "scripts/emp.py",
        mime: "text/plain; charset=utf-8",
        data: Data::Plain(include_bytes!(
            "../../../skills/emp-management/scripts/emp.py"
        )),
    },
    Asset {
        name: "agents/openai.yaml",
        mime: "text/plain; charset=utf-8",
        data: Data::Plain(include_bytes!(
            "../../../skills/emp-management/agents/openai.yaml"
        )),
    },
];

pub(crate) fn asset(name: &str) -> Option<&'static Asset> {
    FILES.iter().find(|asset| asset.name == name)
}

pub(crate) fn sync(config: &Path) -> io::Result<()> {
    let root = config
        .parent()
        .ok_or(io::ErrorKind::InvalidInput)?
        .canonicalize()?
        .join("skills/emp-management");
    let marker = root.join(".emp-managed");
    let owner = b"EMP management skill\n";
    ensure_managed_write_path(&marker).map_err(io::Error::other)?;
    if root.try_exists()? {
        if read_file_limited(&marker, owner.len())? != owner {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
    } else {
        atomic_write_config(&marker, owner).map_err(io::Error::other)?;
    }
    for asset in FILES {
        let path = root.join(asset.name);
        ensure_managed_write_path(&path).map_err(io::Error::other)?;
        let body = asset.body()?;
        if fs::metadata(&path).is_ok_and(|meta| meta.len() == body.len() as u64)
            && read_file_limited(&path, body.len())? == body.as_ref()
        {
            continue;
        }
        atomic_write_config(&path, &body).map_err(io::Error::other)?;
    }
    Ok(())
}

pub(crate) fn visit_owned_files(
    config: &Path,
    visit: &mut impl FnMut(&Path, &fs::Metadata),
) -> io::Result<()> {
    let root = config.with_file_name("skills/emp-management");
    let marker = root.join(".emp-managed");
    let owner = b"EMP management skill\n";
    if ensure_managed_write_path(&marker).is_err()
        || !read_file_limited(&marker, owner.len()).is_ok_and(|bytes| bytes == owner)
    {
        return Ok(());
    }
    for name in std::iter::once(".emp-managed").chain(FILES.iter().map(|file| file.name)) {
        let path = root.join(name);
        if ensure_managed_write_path(&path).is_ok()
            && let Ok(metadata) = fs::symlink_metadata(&path)
        {
            visit(&path, &metadata);
        }
    }
    Ok(())
}
