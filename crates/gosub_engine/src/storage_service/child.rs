//! The storage service process: a `FileLocalStore` behind the filesystem
//! service filter, Landlock-scoped to its directory. Spawned by the engine,
//! not the zygote (which denies `openat`).

use crate::storage::file_store::FileLocalStore;
use crate::storage::StorageArea as _;
use crate::storage_service::protocol::{AreaKey, FromStorage, Tag, ToStorage};
use gosub_ipc::Endpoint;
use std::path::PathBuf;

/// `dir` exists: the broker created it.
pub fn serve(mut link: Endpoint, dir: PathBuf) -> i32 {
    gosub_sandbox::capture_process_title_region();
    gosub_sandbox::set_process_title("gosub-storage", "gosub: storage service");
    gosub_sandbox::lock_down_service(
        "storage",
        gosub_sandbox::ServiceCaps {
            filesystem: true,
            device: false,
        },
        &[(dir.as_path(), true)],
    );

    let own = vec![dir.clone()];
    let store = FileLocalStore::attach(dir);
    // An area whose file cannot be loaded reads as empty (the read calls have
    // no error to give) and refuses every write, so its file is left alone.
    let area = |a: &AreaKey| {
        store
            .area_for(&a.zone, &a.partition, &a.origin)
            .inspect_err(|e| eprintln!("[storage] {e}"))
    };
    let done = |tag, result: anyhow::Result<()>| FromStorage::Done {
        tag,
        error: result.err().map(|e| e.to_string()),
    };
    while let Ok(msg) = link.recv::<ToStorage>() {
        let reply = match msg {
            ToStorage::Ping => FromStorage::Pong,
            ToStorage::Shutdown => break,
            ToStorage::Get { tag, area: a, key } => FromStorage::Value {
                tag,
                value: area(&a).ok().and_then(|area| area.get_item(&key)),
            },
            ToStorage::Set {
                tag,
                area: a,
                key,
                value,
            } => done(tag, area(&a).and_then(|area| area.set_item(&key, &value))),
            ToStorage::Remove { tag, area: a, key } => done(tag, area(&a).and_then(|area| area.remove_item(&key))),
            ToStorage::Clear { tag, area: a } => done(tag, area(&a).and_then(|area| area.clear())),
            ToStorage::Keys { tag, area: a } => FromStorage::Keys {
                tag,
                keys: area(&a).map(|area| area.keys()).unwrap_or_default(),
            },
            ToStorage::Len { tag, area: a } => FromStorage::Len {
                tag,
                len: area(&a).map(|area| area.len() as u64).unwrap_or(0),
            },
            ToStorage::Areas { tag, zone } => areas(&store, tag, &zone),
            ToStorage::Audit { tag } => FromStorage::Audit {
                tag,
                report: gosub_sandbox::audit::run(gosub_sandbox::audit::Role::Storage, &own),
            },
        };
        if link.send(&reply).is_err() {
            break;
        }
    }
    0
}

/// The zone's areas, or `Done` with an error when they cannot be listed or the
/// listing does not fit one frame: sent anyway, the send would fail and end
/// the service.
fn areas(store: &FileLocalStore, tag: Tag, zone: &str) -> FromStorage {
    let reply = match store.areas_for(zone) {
        Ok(areas) => FromStorage::Areas { tag, areas },
        Err(e) => {
            return FromStorage::Done {
                tag,
                error: Some(e.to_string()),
            }
        }
    };
    if gosub_ipc::frame_len(&reply).is_ok_and(|len| len <= u64::from(gosub_ipc::MAX_FRAME_LEN)) {
        return reply;
    }
    FromStorage::Done {
        tag,
        error: Some("the zone's area listing does not fit one frame".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A listing past one frame is answered with an error instead.
    #[test]
    fn a_listing_past_a_frame_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileLocalStore::open(dir.path()).unwrap();
        for name in ["a", "b"] {
            let partition = format!("custom:{}", name.repeat(9 * 1024 * 1024));
            store
                .area_for("zone", &partition, "https://a.test")
                .unwrap()
                .set_item("k", "v")
                .unwrap();
        }
        let whole = FromStorage::Areas {
            tag: 7,
            areas: store.areas_for("zone").unwrap(),
        };
        assert!(gosub_ipc::frame_len(&whole).unwrap() > u64::from(gosub_ipc::MAX_FRAME_LEN));

        let FromStorage::Done { tag: 7, error: Some(_) } = areas(&store, 7, "zone") else {
            panic!("an error, not a reply the link cannot send");
        };
        let FromStorage::Areas { tag: 7, areas } = areas(&store, 7, "other") else {
            panic!("a listing that fits is sent");
        };
        assert!(areas.is_empty());
    }
}
