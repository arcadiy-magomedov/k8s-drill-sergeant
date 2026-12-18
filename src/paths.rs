use anyhow::{bail, Context, Result};
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Paths {
    pub root: PathBuf,
}

impl Paths {
    pub fn discover(explicit: Option<PathBuf>) -> Result<Self> {
        let root = explicit
            .or_else(|| std::env::var_os("KDS_DATA_DIR").map(PathBuf::from))
            .or_else(|| dirs::data_local_dir().map(|p| p.join("k8s-drill-sergeant")))
            .context("Cannot locate a data directory; use --data-dir")?;
        if root.as_os_str().is_empty() {
            bail!("The data directory cannot be empty");
        }
        std::fs::create_dir_all(&root)
            .with_context(|| format!("Cannot create {}", root.display()))?;
        Ok(Self {
            root: root.canonicalize()?,
        })
    }

    pub fn progress(&self) -> PathBuf {
        self.root.join("progress.json")
    }
}
