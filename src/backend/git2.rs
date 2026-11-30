/*! git2 backend for Gleisbau.
 */
use std::collections::HashMap;
use std::hash::Hash;

use git2::BranchType;
use git2::Commit;
use git2::Error;
use git2::Oid;
use git2::Repository;

use crate::settings::Settings;
use crate::track::create_merge_branches;
use crate::track::Binx;
use crate::track::BranchInfo as AbstractBranchInfo;
use crate::track::BranchInfoType;
use crate::track::Builder as AbstractBuilder;
use crate::track::CommitInfo as AbstractCommitInfo;
use crate::track::TrackMap as AbstractTrackMap;
use crate::track::FORK;

pub type BranchInfo = AbstractBranchInfo<Oid>;
pub type Builder = AbstractBuilder<Oid>;
pub type CommitInfo = AbstractCommitInfo<Oid>;
pub type TrackMap = AbstractTrackMap<Oid>;

/// Create a new CommitInfo from a git2 commit
pub fn commit_info_new(commit: &Commit) -> CommitInfo {
    CommitInfo {
        oid: commit.id(),
        parents: commit.parent_ids().collect(),
        children: Vec::new(),
        branch_trace: None,
    }
}

/// For a single refspec, find a base branch to compare against
/// using the branch's upstream tracking ref.
fn find_base_oid(repository: &Repository, refspec: &str, tip_oid: Oid) -> Option<Oid> {
    if let Ok(branch) = repository.find_branch(refspec, BranchType::Local) {
        if let Ok(upstream) = branch.upstream() {
            if let Some(oid) = upstream.get().target() {
                if oid != tip_oid {
                    return Some(oid);
                }
            }
        }
    }

    None
}

fn hide_ancestors_of(repository: &Repository, walk: &mut git2::Revwalk, merge_base: Oid) {
    if let Ok(commit) = repository.find_commit(merge_base) {
        for parent in commit.parents() {
            let _ = walk.hide(parent.id());
        }
    }
}

pub fn configure_revwalk(
    repository: &Repository,
    walk: &mut git2::Revwalk,
    start_point: Option<String>,
    refspecs: &[String],
    include_remote: bool,
) -> Result<(), String> {
    if !refspecs.is_empty() {
        let mut resolved_oids = Vec::with_capacity(refspecs.len());
        for refspec in refspecs {
            let object = repository
                .revparse_single(refspec)
                .map_err(|err| format!("Failed to resolve refspec '{}': {}", refspec, err))?;
            let oid = object.id();
            walk.push(oid).map_err(|err| err.message().to_string())?;
            resolved_oids.push(oid);
        }

        if resolved_oids.len() == 1 {
            // Single refspec: auto-detect base branch
            if let Some(base_oid) = find_base_oid(repository, &refspecs[0], resolved_oids[0]) {
                walk.push(base_oid)
                    .map_err(|err| err.message().to_string())?;
                if let Ok(mb) = repository.merge_base(resolved_oids[0], base_oid) {
                    hide_ancestors_of(repository, walk, mb);
                }
            }
        } else {
            // Multiple refspecs: compute merge-base of all
            let mut base = resolved_oids[0];
            let mut base_found = true;
            for oid in &resolved_oids[1..] {
                match repository.merge_base(base, *oid) {
                    Ok(mb) => base = mb,
                    Err(_) => {
                        base_found = false;
                        break;
                    }
                }
            }
            if base_found {
                hide_ancestors_of(repository, walk, base);
            }
        }
    } else if let Some(start) = start_point {
        let object = repository
            .revparse_single(&start)
            .map_err(|err| format!("Failed to resolve start point '{}': {}", start, err))?;
        walk.push(object.id())
            .map_err(|err| err.message().to_string())?;
    } else {
        // Walk only the refs that become branches. Commits that only other
        // refs reach, such as refs/stash or refs/notes/*, are never put on a
        // branch.
        let globs: &[&str] = if include_remote {
            &["refs/heads/*", "refs/remotes/*", "refs/tags/*"]
        } else {
            &["refs/heads/*"]
        };
        for glob in globs {
            walk.push_glob(glob)
                .map_err(|err| err.message().to_string())?;
        }
    }
    Ok(())
}

/// Walks through the commits and adds each commit's Oid to the children of its parents.
pub fn assign_children(commits: &mut [CommitInfo], indices: &HashMap<Oid, usize>)
where
    Oid: Clone + Copy + Eq + Hash,
{
    for idx in 0..commits.len() {
        let (oid, parents) = {
            let info = &commits[idx];
            (info.oid, info.parents.clone())
        };
        for par_oid in parents {
            if let Some(par_idx) = indices.get(&par_oid) {
                commits[*par_idx].children.push(oid);
            }
        }
    }
}

/// Extracts branches from repository and merge summaries, assigns branches and branch traces to commits.
///
/// Algorithm:
/// * Find all actual branches (incl. target oid) and all extract branches from merge summaries (incl. parent oid)
/// * Sort all branches by persistence
/// * Iterating over all branches in persistence order, trace back over commit parents until a trace is already assigned
pub fn assign_branches(
    repository: &Repository,
    commits: &mut [CommitInfo],
    indices: &HashMap<Oid, usize>,
    settings: &Settings,
) -> Result<Vec<BranchInfo>, String> {
    let mut branch_idx = 0;

    let mut branches = extract_branches(repository, commits, indices, settings)?;

    // We only want to keep branches that has assigned some commit,
    // or that is merged into some other branch.
    // Compute branch index map that deletes the unwanted.
    // The branch-order set by [extract_branches] determines which branch will
    // be first to claim their desired commits.
    let index_map: Vec<_> = (0..branches.len())
        .map(|old_idx_usize| {
            let old_idx = Binx::new(old_idx_usize);
            if let Some(&idx) = &indices.get(&branches[old_idx].target) {
                let info = &mut commits[idx];
                let oid = info.oid;
                let any_assigned =
                    trace_branch(repository, commits, indices, &mut branches, oid, old_idx)
                        .unwrap_or(false);

                // New policy: Do not keep any branch that has no commits assigned.
                // When a commit has multiple labels (branches and/or tags)
                // you must use module label.rs instead.
                // TODO Keep at most one branch per commit, now that labels can
                // deal with multi-branch per commit.
                if any_assigned {
                    branch_idx += 1;
                    Some(Binx::new(branch_idx - 1))
                } else {
                    None
                }
            } else {
                None
            }
        })
        .collect();

    for info in commits.iter_mut() {
        if let Some(trace) = info.branch_trace {
            info.branch_trace = index_map[trace];
        }
    }

    // Update variable 'branches' to remove skipped branches
    let mut branches: Vec<_> = branches
        .into_iter()
        .enumerate()
        .filter_map(|(arr_index, branch)| {
            if index_map[arr_index].is_some() {
                Some(branch)
            } else {
                None
            }
        })
        .collect();

    // A commit that no branch reaches, like a stash or a detached HEAD,
    // starts an anonymous branch with the lowest persistence. Children come
    // before their parents, so the real branches have claimed their commits.
    for idx in 0..commits.len() {
        if commits[idx].branch_trace.is_some() {
            continue;
        }
        let oid = commits[idx].oid;
        let branch_index = Binx::new(branches.len());
        branches.push(BranchInfo {
            target: oid,
            merge_target: None,
            source_branch: None,
            target_branch: None,
            name: format!("anonhead-{}", branches.len()),
            persistence: u8::MAX,
            is_remote: false,
            is_merged: false,
            is_tag: false,
            range: (None, Some(idx)),
        });
        trace_branch(
            repository,
            commits,
            indices,
            &mut branches,
            oid,
            branch_index,
        )
        .map_err(|err| err.message().to_string())?;
    }

    Ok(branches)
}

pub fn correct_fork_merges(
    commits: &[CommitInfo],
    indices: &HashMap<Oid, usize>,
    branches: &mut [BranchInfo],
) -> Result<(), String> {
    for idx in 0..branches.len() {
        if let Some(merge_target) = branches[idx]
            .merge_target
            .and_then(|oid| indices.get(&oid))
            .and_then(|idx| commits.get(*idx))
            .and_then(|info| info.branch_trace)
            .and_then(|trace| branches.get(trace.index()))
        {
            if branches[idx].name == merge_target.name {
                branches[idx].name = format!("{}{}", FORK, branches[idx].name);
            }
        }
    }
    Ok(())
}

pub fn assign_sources_targets(
    commits: &[CommitInfo],
    indices: &HashMap<Oid, usize>,
    branches: &mut [BranchInfo],
) {
    // 1. Identify Target Branches (where does this branch merge INTO?)
    for branch in branches.iter_mut() {
        branch.target_branch = branch
            .merge_target
            .and_then(|oid| indices.get(&oid))
            .and_then(|idx| commits.get(*idx))
            .and_then(|info| info.branch_trace);
    }

    // 2. Identify Source Branches (where did this branch fork FROM?)
    for info in commits {
        for par_oid in info.parents.iter() {
            if let Some(par_info) = indices.get(par_oid).and_then(|&i| commits.get(i)) {
                // If the parent is on a different branch trace, that's our source
                if par_info.branch_trace != info.branch_trace {
                    if let (Some(this_b_idx), Some(src_b_idx)) =
                        (info.branch_trace, par_info.branch_trace)
                    {
                        branches[this_b_idx].source_branch = Some(src_b_idx);
                    }
                }
            }
        }
    }
}

/// Extracts and processes actual Git branches (local and remote) from the repository.
///
/// This function iterates through the branches found in the Git repository,
/// filters them based on the `include_remote` setting, and constructs `BranchInfo`
/// objects for each valid branch. It assigns properties like name, type (local/remote)
/// based on the provided settings.
///
/// Arguments:
/// - `repository`: A reference to the Git `Repository` object.
/// - `indices`: A HashMap mapping commit OIDs to their corresponding indices in the `commits` list.
/// - `settings`: A reference to the application `Settings` containing branch configuration.
///
/// Returns:
/// A `Result` containing a `Vec<BranchInfo>` on success, or a `String` error message on failure.
fn extract_actual_branches(
    repository: &Repository,
    indices: &HashMap<Oid, usize>,
    settings: &Settings,
) -> Result<Vec<BranchInfo>, String> {
    // Determine if remote branches should be included based on settings.
    let filter = if settings.include_remote {
        None
    } else {
        Some(BranchType::Local)
    };

    // Retrieve branches from the repository, handling potential errors.
    let actual_branches = repository
        .branches(filter)
        .map_err(|err| err.message().to_string())?
        .collect::<Result<Vec<_>, Error>>()
        .map_err(|err| err.message().to_string())?;

    // Process each actual branch to create `BranchInfo` objects.
    let valid_branches = actual_branches
        .iter()
        .filter_map(|(br, tp)| {
            let reference = br.get();
            let name_full = reference.name().ok()?;
            let target_oid = reference.target()?;

            // Strip prefix: "refs/heads/" (11) or "refs/remotes/" (13)
            let start_index = match tp {
                BranchType::Local => 11,
                BranchType::Remote => 13,
            };
            let name = name_full.get(start_index..).unwrap_or(name_full);
            let commit_idx = indices.get(&target_oid).cloned();

            let persistence = branch_order(name, &settings.branches.persistence) as u8;

            Some(BranchInfo {
                target: target_oid,
                merge_target: None,
                source_branch: None,
                target_branch: None,
                name: name.to_string(),
                persistence,
                is_remote: &BranchType::Remote == tp,
                is_merged: false,
                is_tag: false,
                range: (None, commit_idx), // Start is unknown yet, end is the branch head
            })
        })
        .collect();

    Ok(valid_branches)
}

/// Iterates through commits, identifies merge commits, and derives branch information
/// from their summaries.
///
/// This function processes each commit in the provided list. If a commit is identified
/// as a merge commit and has a summary, it attempts to parse a branch name from the summary.
/// A `BranchInfo` object is then created for this derived branch, representing the merge
/// point and its properties.
///
/// Arguments:
/// - `repository`: A reference to the Git `Repository` object.
/// - `commits`: A slice of `CommitInfo` objects, representing the commits to process.
/// - `settings`: A reference to the application `Settings` containing branch and merge pattern configuration.
/// - `counter`: A mutable reference to a counter, incremented for each processed merge branch.
///
/// Returns:
/// A `Result` containing a `Vec<BranchInfo>` on success, or a `String` error message on failure.
fn extract_merge_branches(
    repository: &Repository,
    commits: &[CommitInfo],
    settings: &Settings,
) -> Result<Vec<BranchInfo>, String> {
    let mut merge_branches = Vec::new();

    for (idx, info) in commits.iter().enumerate() {
        // Only process if the commit is a merge.
        if info.parents.len() < 2 {
            continue;
        }
        let child_oid = &info.oid;
        let commit = repository
            .find_commit(*child_oid)
            .map_err(|err| err.message().to_string())?;
        let summary = commit.summary().map_err(|err| err.message().to_string())?;

        merge_branches.extend(create_merge_branches(
            &settings.merge_patterns,
            &settings.branches.persistence,
            child_oid,
            summary.unwrap_or(""),
            &info.parents,
            idx + 1, // End index typically points to the commit
        ));
    }
    Ok(merge_branches)
}

/// Extracts Git tags and treats them as branches, assigning appropriate properties.
///
/// This function iterates through all tags in the repository, resolves their target
/// commit OID, and if the target commit is found within the `commits` list,
/// a `BranchInfo` object is created for the tag. Tags are assigned a higher
/// persistence value to ensure they are displayed prominently.
///
/// Arguments:
/// - `repository`: A reference to the Git `Repository` object.
/// - `indices`: A HashMap mapping commit OIDs to their corresponding indices in the `commits` list.
/// - `settings`: A reference to the application `Settings` containing branch configuration.
/// - `counter`: A mutable reference to a counter, incremented for each processed tag.
///
/// Returns:
/// A `Result` containing a `Vec<BranchInfo>` on success, or a `String` error message on failure.
fn extract_tags_as_branches(
    repository: &Repository,
    indices: &HashMap<Oid, usize>,
    settings: &Settings,
) -> Result<Vec<BranchInfo>, String> {
    let mut tags_info = Vec::new();
    let mut tags_raw = Vec::new();

    // Iterate over all tags in the repository.
    repository
        .tag_foreach(|oid, name| {
            tags_raw.push((oid, name.to_vec()));
            true // Continue iteration.
        })
        .map_err(|err| err.message().to_string())?;

    for (oid, name_bytes) in tags_raw {
        // Convert tag name bytes to a UTF-8 string. Tags typically start with "refs/tags/".
        let name = std::str::from_utf8(&name_bytes[5..]).map_err(|err| err.to_string())?;

        // Resolve the target OID of the tag. It could be a tag object or directly a commit.
        let target = repository
            .find_tag(oid)
            .map(|tag| tag.target_id())
            .or_else(|_| repository.find_commit(oid).map(|_| oid)); // If not a tag object, try as a direct commit.

        if let Ok(target_oid) = target {
            // If the target commit is within our processed commits, create a BranchInfo.
            if let Some(target_index) = indices.get(&target_oid) {
                // Create the BranchInfo object for the tag.
                let tag_info = BranchInfo::new(
                    target_oid,
                    None, // No merge OID for tags.
                    name.to_string(),
                    settings.branches.persistence.len() as u8 + 1, // Tags usually have highest persistence.
                    BranchInfoType::Tag,
                    Some(*target_index),
                );
                tags_info.push(tag_info);
            }
        }
    }
    Ok(tags_info)
}

/// Extracts (real or derived from merge summary) and assigns basic properties to branches and tags.
///
/// This function orchestrates the extraction of branch information from various sources:
/// 1. Actual Git branches (local and remote).
/// 2. Branches derived from merge commit summaries.
/// 3. Git tags, treated as branches for visualization purposes.
///
/// It combines the results from these extraction steps, sorts them based on
/// persistence and merge status, and returns a comprehensive list of `BranchInfo` objects.
///
/// Arguments:
/// - `repository`: A reference to the Git `Repository` object.
/// - `commits`: A slice of `CommitInfo` objects, representing all relevant commits.
/// - `indices`: A HashMap mapping commit OIDs to their corresponding indices in the `commits` list.
/// - `settings`: A reference to the application `Settings` containing all necessary configuration.
///
/// Returns:
/// A `Result` containing a `Vec<BranchInfo>` on success, or a `String` error message on failure.
fn extract_branches(
    repository: &Repository,
    commits: &[CommitInfo],
    indices: &HashMap<Oid, usize>,
    settings: &Settings,
) -> Result<Vec<BranchInfo>, String> {
    let mut all_branches: Vec<BranchInfo> = Vec::new();

    // 1. Extract actual local and remote branches.
    let actual_branches = extract_actual_branches(repository, indices, settings)?;
    all_branches.extend(actual_branches);

    // 2. Extract branches derived from merge commit summaries.
    let merge_branches = extract_merge_branches(repository, commits, settings)?;
    all_branches.extend(merge_branches);

    // 3. Extract tags and treat them as branches for visualization.
    let tags_as_branches = extract_tags_as_branches(repository, indices, settings)?;
    all_branches.extend(tags_as_branches);

    // Sort all collected branches and tags.
    // Sorting criteria: first by persistence, then by whether they are merged (unmerged first).
    all_branches.sort_by_cached_key(|branch| (branch.persistence, !branch.is_merged));

    Ok(all_branches)
}

/// Traces back a branch by following 1st commit parent,
/// until a commit is reached that already has a trace.
///
/// Returns true if any commits was assigned to this branch
pub fn trace_branch(
    repository: &Repository,
    commits: &mut [CommitInfo],
    indices: &HashMap<Oid, usize>,
    branches: &mut [BranchInfo],
    oid: Oid,
    branch_index: Binx,
) -> Result<bool, Error> {
    let mut curr_oid = oid;
    let mut prev_index: Option<usize> = None;
    let mut start_index: Option<i32> = None;
    let mut any_assigned = false;

    while let Some(index) = indices.get(&curr_oid) {
        let info = &mut commits[*index];

        if let Some(old_trace) = info.branch_trace {
            // Compare names and ranges without touching visuals
            let (old_name, old_range_start) = {
                let old_branch = &branches[old_trace];
                (old_branch.name.clone(), old_branch.range.0)
            };

            let new_name = &branches[branch_index].name;
            let old_end_val = old_range_start.unwrap_or(0);
            let new_end_val = branches[branch_index].range.0.unwrap_or(0);

            if new_name == &old_name && old_end_val >= new_end_val {
                // Branch continuation logic
                let old_branch = &mut branches[old_trace];
                update_branch_range(old_branch, *index);
            } else {
                // Determine the start_index for the branch visual range
                start_index = determine_start_index(commits, indices, prev_index, index, &curr_oid);
                break;
            }
        }

        info.branch_trace = Some(branch_index);
        any_assigned = true;

        let commit = repository.find_commit(curr_oid)?;
        if commit.parent_count() == 0 {
            start_index = Some(*index as i32);
            break;
        }
        prev_index = Some(*index);
        curr_oid = commit.parent_id(0)?;
    }

    // Finalize the range for this branch
    let branch = &mut branches[branch_index];
    finalize_branch_range(branch, start_index);

    Ok(any_assigned)
}

fn update_branch_range(old_branch: &mut BranchInfo, index: usize) {
    old_branch.range.0 = Some(index);
    if let Some(old_limit) = old_branch.range.1 {
        if index > old_limit {
            old_branch.range = (None, None);
        }
    }
}

fn determine_start_index(
    commits: &[CommitInfo],
    indices: &HashMap<Oid, usize>,
    prev_index: Option<usize>,
    index: &usize,
    curr_oid: &Oid,
) -> Option<i32> {
    match prev_index {
        None => Some(*index as i32 - 1),
        Some(p_idx) => {
            if commits[p_idx].is_merge() {
                let mut temp_index = p_idx;
                for sibling_oid in &commits[*index].children {
                    if sibling_oid != curr_oid {
                        if let Some(&sib_idx) = indices.get(sibling_oid) {
                            if sib_idx > temp_index {
                                temp_index = sib_idx;
                            }
                        }
                    }
                }
                Some(temp_index as i32)
            } else {
                Some(*index as i32 - 1)
            }
        }
    }
}

fn finalize_branch_range(branch: &mut BranchInfo, start_index: Option<i32>) {
    if let Some(end) = branch.range.0 {
        if let Some(si) = start_index {
            if si < end as i32 {
                branch.range = (None, None);
            } else {
                branch.range = (branch.range.0, Some(si as usize));
            }
        } else {
            branch.range = (branch.range.0, None);
        }
    } else {
        branch.range = (branch.range.0, start_index.map(|si| si as usize));
    }
}

use crate::track::branch_order;

#[cfg(test)]
mod tests {
    use super::*;
    use git2::{Signature, Time};

    #[test]
    fn revwalk_skips_commits_that_only_other_refs_reach() {
        let path = std::env::temp_dir().join(format!("gleisbau-revwalk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let repository = Repository::init(&path).unwrap();
        let tree = repository
            .find_tree(repository.index().unwrap().write_tree().unwrap())
            .unwrap();
        let mut branch_commits = Vec::new();
        for i in 1..=3 {
            let sig = Signature::new("test", "test@example.com", &Time::new(i, 0)).unwrap();
            let parents: Vec<Commit> = repository
                .head()
                .ok()
                .map(|head| head.peel_to_commit().unwrap())
                .into_iter()
                .collect();
            let parents: Vec<&Commit> = parents.iter().collect();
            let oid = repository
                .commit(Some("HEAD"), &sig, &sig, "commit", &tree, &parents)
                .unwrap();
            branch_commits.insert(0, oid);
        }
        // The newest commit is the one in refs/notes/commits.
        let sig = Signature::new("test", "test@example.com", &Time::new(10, 0)).unwrap();
        repository
            .note(&sig, &sig, None, branch_commits[0], "note", false)
            .unwrap();

        for include_remote in [true, false] {
            let mut walk = repository.revwalk().unwrap();
            walk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::TIME)
                .unwrap();
            configure_revwalk(&repository, &mut walk, None, &[], include_remote).unwrap();
            let walked: Vec<Oid> = walk.map(|oid| oid.unwrap()).collect();
            assert_eq!(walked, branch_commits);
        }

        drop(tree);
        drop(repository);
        std::fs::remove_dir_all(&path).unwrap();
    }
}
