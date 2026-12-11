//! Moving to another destination (SPEC §9.6: "Changing the destination copies
//! the existing files to the new one before switching").

use super::{ArchiveSink, GetOutcome, MACHINES_PREFIX, Result, scratch_dir};

/// Outcome of [`copy_archive`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyReport {
    /// Objects copied to the new destination.
    pub copied: u64,
    /// Objects the new destination already had (kept; merged by the next
    /// pull).
    pub already_there: u64,
    /// Keys whose content is not on this Mac (iCloud placeholders); they
    /// were not copied.
    pub not_local: Vec<String>,
}

/// Copy every object of `from` that `to` lacks, except `self_id`'s own
/// machine folder: the caller marks this machine's months dirty and pushes
/// them to `to` instead, so they are written from the database rather than
/// from possibly stale copies. Objects `to` already has are left alone.
pub fn copy_archive(
    from: &dyn ArchiveSink,
    to: &dyn ArchiveSink,
    self_id: &str,
) -> Result<CopyReport> {
    let mut report = CopyReport::default();
    let own = format!("{MACHINES_PREFIX}{self_id}/");
    let existing: std::collections::HashSet<String> =
        to.list("")?.into_iter().map(|o| o.key).collect();
    let scratch = scratch_dir()?;
    let tmp = scratch.path().join("copy");
    for object in from.list("")? {
        if object.key.starts_with(&own) {
            continue;
        }
        if existing.contains(&object.key) {
            report.already_there += 1;
            continue;
        }
        if !object.local {
            report.not_local.push(object.key);
            continue;
        }
        match from.get(&object.key, &tmp)? {
            GetOutcome::Downloaded => {
                to.put_atomic(&object.key, &tmp)?;
                report.copied += 1;
            }
            GetOutcome::NotLocal => report.not_local.push(object.key),
        }
    }
    Ok(report)
}
