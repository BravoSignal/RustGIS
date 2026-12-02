//! Bounded asynchronous reads of local styles. Parsed styles survive pending TileJSON fetches.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use web_time::Duration;

type Answer = Arc<Mutex<Option<Result<Arc<Style>, String>>>>;
struct Read {
    started: Instant,
    used: Instant,
    answer: Answer,
}
type Reads = HashMap<String, Read>;
const MAX_READS: usize = 4;
const MAX_STYLES: usize = super::MAX_RESOLVED;
pub(super) const REFRESH: Duration = Duration::from_secs(60);
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Releases the reserved slot even if a cancellation callback panics or spawning fails.
struct Slot;
impl Drop for Slot {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

fn reads() -> &'static Mutex<Reads> {
    static READS: OnceLock<Mutex<Reads>> = OnceLock::new();
    READS.get_or_init(Mutex::default)
}

/// Refresh drops retained documents. Detached completions only update their own answer cell.
pub(super) fn forget() {
    reads().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Removes only this read, preserving a replacement created by a cache refresh.
fn remove(path: &str, answer: &Answer) {
    let mut all = reads().lock().unwrap_or_else(|e| e.into_inner());
    if all.get(path).is_some_and(|read| Arc::ptr_eq(&read.answer, answer)) {
        all.remove(path);
    }
}

/// Reads and parses on a counted worker; at most four files can occupy storage threads.
/// Refreshes once a minute or on the map's explicit cache refresh, without filesystem I/O here.
pub(super) fn get(path: &str) -> Result<Option<Arc<Style>>, String> {
    let mut all = reads().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(read) = all.get_mut(path) {
        read.used = Instant::now();
        let result = read.answer.lock().unwrap_or_else(|e| e.into_inner());
        if result.is_none() {
            return if read.started.elapsed() > Duration::from_secs(30) {
                Err(format!("{path}: the style file read has not answered within 30 seconds"))
            } else {
                Ok(None)
            };
        }
        if read.started.elapsed() < REFRESH {
            return result.clone().transpose();
        }
    }
    // Prefer keeping the styles being drawn; never evict a read still under way.
    if all.len() >= MAX_STYLES && !all.contains_key(path) {
        let oldest = all
            .iter()
            .filter(|(_, read)| read.answer.lock().unwrap_or_else(|e| e.into_inner()).is_some())
            .min_by_key(|(_, read)| read.used)
            .map(|(path, _)| path.clone());
        if let Some(oldest) = oldest {
            all.remove(&oldest);
        } else {
            return Ok(None);
        }
    }
    if ACTIVE.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| (n < MAX_READS).then_some(n + 1)).is_err() {
        let stalled = all.values().any(|read| {
            read.started.elapsed() > Duration::from_secs(30) && read.answer.lock().unwrap_or_else(|e| e.into_inner()).is_none()
        });
        return if stalled {
            Err("style file reads are occupied by stalled storage; retry after storage responds".into())
        } else {
            Ok(None)
        };
    }
    let answer: Answer = Arc::new(Mutex::new(None));
    all.insert(path.to_string(), Read { started: Instant::now(), used: Instant::now(), answer: answer.clone() });
    let name = path.to_string();
    let still = cache::current_still();
    let counted = cache::Counted::start();
    let slot = Slot;
    drop(all);
    let worker_answer = answer.clone();
    let worker_name = name.clone();
    let worker_still = still.clone();
    let spawned = std::thread::Builder::new().name("rustgis-style-file".into()).spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cache::with_optional_still(worker_still, || {
                cache::check_still(&cache::current_still())?;
                let doc = super::read_local_style(&name)?;
                cache::check_still(&cache::current_still())?;
                let style = Style::parse(&doc)?;
                cache::check_still(&cache::current_still())?;
                Ok(Arc::new(style))
            })
        }))
        .unwrap_or_else(|_| Err("the style file reader could not finish".into()));
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cache::check_still(&still).is_ok())).unwrap_or(false) {
            *worker_answer.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
        } else {
            remove(&worker_name, &worker_answer);
        }
        drop(slot);
        drop(counted);
    });
    if let Err(error) = spawned {
        let error = format!("could not start a style file read: {error}");
        remove(path, &answer);
        return Err(error);
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_finished_styles_do_not_exhaust_the_session_cache() {
        let _turn = cache::turn();
        super::forget();
        let dir = std::env::temp_dir().join(format!("rustgis-style-eviction-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..=MAX_STYLES {
            let path = dir.join(format!("{i}.json"));
            std::fs::write(&path, r#"{"version":8,"sources":{},"layers":[]}"#).unwrap();
            let name = path.display().to_string();
            assert!(get(&name).unwrap().is_none());
            cache::wait(std::time::Duration::from_secs(2));
            assert!(get(&name).unwrap().is_some(), "style {i} loads after earlier projects");
        }
        assert_eq!(reads().lock().unwrap().len(), MAX_STYLES);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// More files than worker slots retain their parsed documents while sources are pending.
    #[test]
    fn five_styles_reuse_their_documents_and_cancelled_reads_do_not_poison_other_callers() {
        let _turn = cache::turn();
        super::forget();
        let dir = std::env::temp_dir().join(format!("rustgis-five-styles-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut names = Vec::new();
        for i in 0..5 {
            let path = dir.join(format!("{i}.json"));
            std::fs::write(&path, r#"{"version":8,"sources":{},"layers":[]}"#).unwrap();
            let name = path.display().to_string();
            assert!(get(&name).unwrap().is_none());
            cache::wait(std::time::Duration::from_secs(2));
            assert!(get(&name).unwrap().is_some());
            std::fs::remove_file(&path).unwrap();
            names.push(name);
        }
        for name in names {
            assert!(get(&name).unwrap().is_some());
        }
        super::forget();
        let path = dir.join("retry.json");
        std::fs::write(&path, r#"{"version":8,"sources":{},"layers":[]}"#).unwrap();
        let name = path.display().to_string();
        cache::with_still(Arc::new(|| false), || assert!(get(&name).unwrap().is_none()));
        cache::wait(std::time::Duration::from_secs(2));
        assert!(get(&name).unwrap().is_none(), "a live caller retries the cancelled read");
        cache::wait(std::time::Duration::from_secs(2));
        assert!(get(&name).unwrap().is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parsed_style_is_retained_until_refresh_and_refresh_reads_again() {
        let _turn = cache::turn();
        super::forget();
        let dir = std::env::temp_dir().join(format!("rustgis-local-style-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("style.json");
        std::fs::write(&path, r#"{"version":8,"sources":{},"layers":[]}"#).unwrap();
        let name = path.to_str().unwrap();
        assert!(get(name).unwrap().is_none());
        cache::wait(std::time::Duration::from_secs(2));
        let first = get(name).unwrap().expect("counted read completed");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(get(name).unwrap().unwrap(), first, "pending source polls reuse the parsed style");
        super::forget();
        assert!(get(name).unwrap().is_none());
        cache::wait(std::time::Duration::from_secs(2));
        assert!(get(name).unwrap_err().contains("style.json"));
        std::fs::remove_dir(&dir).unwrap();
    }
}
