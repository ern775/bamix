//! The client's list of paired workers.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::files::{lock_dir, read_optional, write_private};
use crate::record::{Record, with_default_port};

pub struct Machines {
    file: PathBuf,
}

impl Machines {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }

    pub fn list(&self) -> Result<Vec<Record>> {
        let Some(text) = read_optional(&self.file)? else {
            return Ok(Vec::new());
        };
        serde_json::from_str(&text)
            .with_context(|| format!("invalid machine list {}", self.file.display()))
    }

    /// Adds a worker, replacing an entry of the same name.
    pub fn add(&self, record: Record) -> Result<()> {
        record.validate()?;
        self.edit(|list| {
            list.retain(|r| r.name != record.name);
            list.push(record);
            Ok(())
        })
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        self.edit(|list| {
            let before = list.len();
            list.retain(|r| r.name != name);
            if list.len() == before {
                bail!("no machine named {name:?}");
            }
            Ok(())
        })
    }

    /// Looks a worker up by name, then by address.
    pub fn find(&self, wanted: &str) -> Result<Record> {
        let list = self.list()?;
        if let Some(r) = list.iter().find(|r| r.name == wanted) {
            return Ok(r.clone());
        }
        let address = with_default_port(wanted);
        let mut matches = list.into_iter().filter(|r| r.address == address);
        match (matches.next(), matches.next()) {
            (Some(r), None) => Ok(r),
            (Some(_), Some(_)) => bail!("several machines have address {address}; use the name"),
            (None, _) => bail!("{wanted:?} is not paired; see `bamix machine add`"),
        }
    }

    fn edit(&self, change: impl FnOnce(&mut Vec<Record>) -> Result<()>) -> Result<()> {
        let dir = self.file.parent().unwrap_or(Path::new("."));
        let _lock = lock_dir(dir)?;
        let mut list = self.list()?;
        change(&mut list)?;
        write_private(&self.file, &serde_json::to_vec_pretty(&list)?)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::record::sample;

    #[test]
    fn add_find_replace_remove() {
        let t = tempfile::tempdir().unwrap();
        let m = Machines::new(t.path().join("c/machines.json"));
        assert!(m.list().unwrap().is_empty());
        m.add(sample("a", "10.0.0.1")).unwrap();
        m.add(sample("b", "10.0.0.2")).unwrap();
        m.add(sample("a", "10.0.0.3")).unwrap();
        assert_eq!(m.list().unwrap().len(), 2);
        assert_eq!(m.find("a").unwrap().address, "10.0.0.3:7447");
        assert_eq!(m.find("10.0.0.2").unwrap().name, "b");
        assert!(m.find("10.0.0.1").is_err());

        let mode = std::fs::metadata(t.path().join("c/machines.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);

        m.remove("a").unwrap();
        assert!(m.remove("a").is_err());
    }
}
