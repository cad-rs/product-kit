//! The browser's origin-private file system (OPFS) as a storage provider
//! (web builds): a private folder tree per site, kept by the browser, that
//! the in-app picker browses. Keys are `/`-separated paths from its root.
//!
//! Only the asynchronous API is used: the synchronous access handles exist in
//! workers only, and the app runs on the page's thread. Native builds never
//! compile this module.

use js_sys::{Promise, Reflect};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    FileSystemDirectoryHandle, FileSystemFileHandle, FileSystemGetDirectoryOptions,
    FileSystemGetFileOptions, FileSystemHandle, FileSystemHandleKind, FileSystemWritableFileStream,
};

use crate::storage::{join_key, Entry, StorageFuture, StorageProvider};

/// The provider id web builds register OPFS under.
pub const ID: &str = "opfs";

/// The OPFS storage provider.
pub struct Opfs;

impl StorageProvider for Opfs {
    fn label(&self) -> &str {
        "Browser storage"
    }

    fn read(&self, key: &str) -> StorageFuture<Vec<u8>> {
        let key = key.to_string();
        Box::pin(async move {
            let file: web_sys::File = resolve(file_handle(&key, false).await?.get_file()).await?;
            blob_bytes(&file).await
        })
    }

    fn write(&self, key: &str, bytes: Vec<u8>) -> StorageFuture<()> {
        let key = key.to_string();
        Box::pin(async move {
            let handle = file_handle(&key, true).await?;
            // Safari only gained writable streams on the page's thread in 2025.
            if !has_method(&handle, "createWritable") {
                return Err("This browser can't write to browser storage".to_string());
            }
            // The stream writes to a swap file that `close` moves into place,
            // so an interrupted write leaves the old content.
            let stream: FileSystemWritableFileStream = resolve(handle.create_writable()).await?;
            JsFuture::from(stream.write_with_u8_array(&bytes).map_err(js_error)?)
                .await
                .map_err(js_error)?;
            JsFuture::from(stream.close()).await.map_err(js_error)?;
            Ok(())
        })
    }

    fn list(&self, dir: &str) -> StorageFuture<Vec<Entry>> {
        let dir = dir.to_string();
        Box::pin(async move {
            let handle = dir_handle(&dir, false).await?;
            let entries = handle.values();
            let mut listing = Vec::new();
            loop {
                let next: js_sys::IteratorNext = resolve(entries.next().map_err(js_error)?).await?;
                if next.done() {
                    return Ok(listing);
                }
                let item: FileSystemHandle = next.value().unchecked_into();
                let name = item.name();
                listing.push(Entry {
                    key: join_key(&dir, &name),
                    is_dir: item.kind() == FileSystemHandleKind::Directory,
                    name,
                });
            }
        })
    }

    fn create_dir(&self, key: &str) -> StorageFuture<()> {
        let key = key.to_string();
        Box::pin(async move { dir_handle(&key, true).await.map(|_| ()) })
    }
}

/// The folder at `path`, its missing folders created when `create`.
async fn dir_handle(path: &str, create: bool) -> Result<FileSystemDirectoryHandle, String> {
    let storage = web_sys::window()
        .map(|window| window.navigator().storage())
        .filter(|storage| has_method(storage, "getDirectory"))
        .ok_or_else(|| "This browser has no browser storage (OPFS)".to_string())?;
    let mut dir: FileSystemDirectoryHandle = resolve(storage.get_directory()).await?;
    let options = FileSystemGetDirectoryOptions::new();
    options.set_create(create);
    for part in path.split('/').filter(|part| !part.is_empty()) {
        dir = resolve(dir.get_directory_handle_with_options(part, &options)).await?;
    }
    Ok(dir)
}

/// The file at `key`, created (with its folders) when `create`.
async fn file_handle(key: &str, create: bool) -> Result<FileSystemFileHandle, String> {
    let (dir, name) = key.rsplit_once('/').unwrap_or(("", key));
    let options = FileSystemGetFileOptions::new();
    options.set_create(create);
    resolve(dir_handle(dir, create).await?.get_file_handle_with_options(name, &options)).await
}

fn has_method(object: &JsValue, name: &str) -> bool {
    Reflect::get(object, &name.into()).is_ok_and(|method| method.is_function())
}

/// Await `promise` and cast what it resolves to.
async fn resolve<T: JsCast>(promise: Promise) -> Result<T, String> {
    Ok(JsFuture::from(promise).await.map_err(js_error)?.unchecked_into())
}

/// Spawn a background write to OPFS (the autosave path). The caller does not
/// wait; a failed write is left to the next autosave attempt.
pub fn write_background(key: &str, bytes: Vec<u8>) {
    use crate::storage::StorageProvider as _;
    let key = key.to_string();
    wasm_bindgen_futures::spawn_local(async move {
        let _ = Opfs.write(&key, bytes).await;
    });
}

/// Spawn a background read of every file directly under `dir` (the web
/// crash-recovery path). The `(key, bytes)` pairs come back on `tx`; a
/// missing directory sends an empty list.
pub fn read_all_background(
    dir: &str,
    tx: std::sync::mpsc::Sender<Vec<(String, Vec<u8>)>>,
) {
    use crate::storage::StorageProvider as _;
    let dir = dir.to_string();
    wasm_bindgen_futures::spawn_local(async move {
        let mut entries = Vec::new();
        if let Ok(listing) = Opfs.list(&dir).await {
            for entry in listing {
                if entry.is_dir {
                    continue;
                }
                if let Ok(bytes) = Opfs.read(&entry.key).await {
                    entries.push((entry.key, bytes));
                }
            }
        }
        let _ = tx.send(entries);
    });
}

/// Remove one file in the background.
pub fn remove_background(key: &str) {
    let key = key.to_string();
    wasm_bindgen_futures::spawn_local(async move {
        let _ = remove_file(&key).await;
    });
}

/// Remove every file directly under `dir` in the background (a clean exit
/// clears stale autosaves before they could be recovered after a later
/// crash).
pub fn clear_background(dir: &str) {
    use crate::storage::StorageProvider as _;
    let dir = dir.to_string();
    wasm_bindgen_futures::spawn_local(async move {
        let Ok(listing) = Opfs.list(&dir).await else {
            return;
        };
        for entry in listing {
            if !entry.is_dir {
                let _ = remove_file(&entry.key).await;
            }
        }
    });
}

async fn remove_file(key: &str) -> Result<(), String> {
    let (dir, name) = key.rsplit_once('/').unwrap_or(("", key));
    let handle = dir_handle(dir, false).await?;
    let _: JsValue = resolve(handle.remove_entry(name)).await?;
    Ok(())
}

/// The bytes of a blob (a `File` is one).
async fn blob_bytes(blob: &web_sys::Blob) -> Result<Vec<u8>, String> {
    let buffer: JsValue = resolve(blob.array_buffer()).await?;
    Ok(js_sys::Uint8Array::new(&buffer).to_vec())
}

/// A user-readable message for a rejected promise or a thrown JS error.
fn js_error(error: JsValue) -> String {
    let Some(error) = error.dyn_ref::<web_sys::DomException>() else {
        return format!("{error:?}");
    };
    match error.name().as_str() {
        "NotFoundError" => "not found".to_string(),
        "TypeMismatchError" => "a file and a folder have the same name".to_string(),
        "QuotaExceededError" => "browser storage is full".to_string(),
        "NoModificationAllowedError" => "the file is in use by another tab".to_string(),
        _ => error.message(),
    }
}
