//! A value kept in a JSON file in the app's data folder: read once, written whole on every change,
//! through a temporary file, so a crash in the middle of a write never leaves half a file behind.

use std::path::PathBuf;
use std::sync::Mutex;

use serde::de::DeserializeOwned;
use serde::Serialize;

pub struct JsonStore<T> {
    file: PathBuf,
    current: Mutex<T>,
}

impl<T: Serialize + DeserializeOwned + Clone + Default> JsonStore<T> {
    /// What the file holds, or the default when it is missing or cannot be read. A file that cannot
    /// be read is kept beside it as `.bad`, since the next save replaces it.
    pub fn new(file: impl Into<PathBuf>) -> JsonStore<T> {
        let file = file.into();
        let current = match std::fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                let _ = std::fs::copy(&file, file.with_extension("json.bad"));
                T::default()
            }),
            Err(_) => T::default(),
        };
        JsonStore { file, current: Mutex::new(current) }
    }

    pub fn get(&self) -> T {
        self.current.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Changes the value and saves it. A failed write keeps the change for this session rather than
    /// losing it.
    pub fn update(&self, change: impl FnOnce(&mut T)) -> T {
        let mut current = self.current.lock().unwrap_or_else(|p| p.into_inner());
        change(&mut current);
        // Written under the lock, so two changes can never land on disk in the wrong order.
        if let Ok(text) = serde_json::to_string_pretty(&*current) {
            if let Some(dir) = self.file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let tmp = self.file.with_extension("json.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &self.file);
            }
        }
        current.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_saved_and_read_back_and_a_bad_file_reads_as_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sub").join("list.json");
        let store: JsonStore<Vec<String>> = JsonStore::new(&file);
        assert!(store.get().is_empty(), "missing file: the default");
        store.update(|list| list.push("one".into()));
        assert_eq!(JsonStore::<Vec<String>>::new(&file).get(), ["one"]);
        std::fs::write(&file, "{not json").unwrap();
        assert!(JsonStore::<Vec<String>>::new(&file).get().is_empty());
        assert_eq!(std::fs::read_to_string(file.with_extension("json.bad")).unwrap(), "{not json", "kept before the next save replaces it");
    }
}
