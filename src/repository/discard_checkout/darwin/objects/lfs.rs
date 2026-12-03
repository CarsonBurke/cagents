use super::*;

pub(super) fn capture<E: ProcessExecutor>(
    checkout: &DiscardCheckout,
    service: &RepositoryService<E>,
    git: CommandSpec,
    source: &SourceObjects<'_>,
    config: &[u8],
    selected: &[IndexEntry],
    snapshot: &Snapshot<'_>,
) -> Result<CommandSpec, RepositoryError> {
    let cancellation = snapshot.cancellation;
    let common = snapshot.common;
    if !config_entries(config).any(|entry| entry.starts_with(b"filter.lfs.")) {
        return Ok(git);
    }

    let lfs_blobs = lfs_blobs(service, &git, selected, cancellation)?;
    if !lfs_blobs.is_empty() {
        let media = lfs_pointers(service, &git, &lfs_blobs, cancellation)?;
        if !media.is_empty() {
            let storage = config_entries(config)
                .filter_map(|entry| entry.strip_prefix(b"lfs.storage\n"))
                .last()
                .filter(|value| !value.is_empty())
                .map_or_else(|| PathBuf::from("lfs"), bytes_to_path);
            retain_lfs_media(checkout, source, &storage, common, media, snapshot)?;
        }

        // Git LFS can read .lfsconfig from the index, then HEAD, when there
        // is no worktree copy. Its remote settings matter on a cache miss.
        if !checkout.root.path().join(".lfsconfig").is_file() {
            let listing = read_options(git.clone()).args(["ls-files", "--stage", "-z"]);
            let config_path = RepoPath::parse(".lfsconfig").expect("constant repository path");
            let index_config = index_entries(
                service,
                &listing,
                std::slice::from_ref(&config_path),
                cancellation,
            )?
            .into_iter()
            .find(|entry| {
                entry.path == config_path && entry.stage == 0 && entry.mode != GITLINK_MODE
            });
            let mut config_objects =
                head_lfs_config(service, &source.read(git.clone()), cancellation)?;
            if let Some(entry) = index_config {
                config_objects.insert(entry.oid);
            }
            pack(service, source, &git, common, config_objects, cancellation)?;
        }
    }

    let mut storage_override = OsString::from("lfs.storage=");
    storage_override.push(common.join("lfs"));
    Ok(git.arg("-c").arg(storage_override))
}
fn lfs_blobs<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    git: &CommandSpec,
    selected: &[IndexEntry],
    cancellation: &CancellationToken,
) -> Result<Vec<Oid>, RepositoryError> {
    let mut seen = HashSet::new();
    let mut blobs = Vec::new();
    // Limit both the check-attr input and its NUL-delimited response.
    for batch in selected.chunks(512) {
        let input = pathspec_input(
            &batch
                .iter()
                .map(|entry| entry.path.clone())
                .collect::<Vec<_>>(),
        );
        let command = read_options(git.clone())
            .args(["check-attr", "-z", "--stdin", "filter"])
            .stdin(input);
        let output = service.run_checked(&command, cancellation)?;
        let fields = nul_fields(&output.stdout, "git check-attr").map_err(discard_io)?;
        let records = fields.chunks_exact(3);
        if !records.remainder().is_empty() || records.len() != batch.len() {
            return Err(discard_io("incomplete Git filter attributes").into());
        }
        for (record, entry) in records.zip(batch) {
            if record[0] != entry.path.as_bytes() || record[1] != b"filter" {
                return Err(discard_io("unexpected Git filter attributes").into());
            }
            if record[2] == b"lfs" && entry.mode != SYMLINK_MODE && seen.insert(entry.oid.clone()) {
                blobs.push(entry.oid.clone());
            }
        }
    }
    Ok(blobs)
}

fn lfs_pointers<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    git: &CommandSpec,
    blobs: &[Oid],
    cancellation: &CancellationToken,
) -> Result<Vec<LfsPointer>, RepositoryError> {
    const POINTER_LIMIT: u64 = 1024;
    let mut pointers = HashSet::new();
    for batch in blobs.chunks(512) {
        let mut input = Vec::new();
        for oid in batch {
            writeln!(input, "{}", oid.as_str()).map_err(discard_io)?;
        }
        let cat_file = read_options(git.clone()).arg("cat-file");
        let output = run_read(
            service,
            &cat_file.clone().arg("--batch-check").stdin(input),
            cancellation,
        )?;
        let mut small = Vec::new();
        for line in git_lines(&output.stdout) {
            let line = std::str::from_utf8(line).map_err(discard_io)?;
            let mut fields = line.split(' ');
            let oid = fields.next().unwrap_or_default();
            if fields.next() == Some("blob")
                && fields
                    .next()
                    .and_then(|size| size.parse::<u64>().ok())
                    .is_some_and(|size| size <= POINTER_LIMIT)
            {
                writeln!(
                    small,
                    "{}",
                    Oid::parse_object(oid).map_err(discard_io)?.as_str()
                )
                .map_err(discard_io)?;
            }
        }
        if small.is_empty() {
            continue;
        }
        let output = run_read(service, &cat_file.arg("--batch").stdin(small), cancellation)?;
        for blob in invalid_output(
            parse_batch_blobs(&output.stdout, "git cat-file --batch"),
            output,
        )? {
            if let BatchObject::Content(bytes) = blob
                && let Some(pointer) = LfsPointer::parse(&bytes)
            {
                pointers.insert(pointer);
            }
        }
    }
    Ok(pointers.into_iter().collect())
}

fn head_lfs_config<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    source: &CommandSpec,
    cancellation: &CancellationToken,
) -> Result<HashSet<Oid>, RepositoryError> {
    let revision = source
        .clone()
        .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]);
    let output = service.run(&revision, cancellation)?;
    if output.exit_code == Some(1) && output.stderr.is_empty() {
        return Ok(HashSet::new());
    }
    if !output.success {
        return Err(git_failure(&revision, output).into());
    }
    let output = require_complete(output)?;
    let head = object_id(output.stdout.trim_ascii_end())?;
    let output = run_read(
        service,
        &source
            .clone()
            .args(["ls-tree", "-z", head.as_str(), "--", ".lfsconfig"]),
        cancellation,
    )?;
    let entries = invalid_output(parse_tree_entries(&output.stdout), output)?;
    let Some(entry) = entries
        .first()
        .filter(|entry| entry.mode == 0o100_644 || entry.mode == 0o100_755)
    else {
        return Ok(HashSet::new());
    };
    let output = run_read(
        service,
        &source
            .clone()
            .args(["rev-parse", "--verify"])
            .arg(format!("{}^{{tree}}", head.as_str())),
        cancellation,
    )?;
    Ok(HashSet::from([
        head,
        object_id(output.stdout.trim_ascii_end())?,
        entry.oid.clone(),
    ]))
}

#[derive(PartialEq, Eq, Hash)]
struct LfsPointer {
    oid: String,
    size: u64,
}

impl LfsPointer {
    fn parse(input: &[u8]) -> Option<Self> {
        let mut lines = std::str::from_utf8(input).ok()?.trim().lines();
        if !matches!(
            lines.next()?.strip_prefix("version ")?.trim(),
            "https://git-lfs.github.com/spec/v1"
                | "https://hawser.github.com/spec/v1"
                | "http://git-media.io/v/2"
        ) {
            return None;
        }
        let oid = lines
            .by_ref()
            .find_map(|line| line.strip_prefix("oid sha256:"))?
            .trim();
        let size = lines
            .find_map(|line| line.strip_prefix("size "))?
            .trim()
            .parse()
            .ok()?;
        (size > 0
            && oid.len() == 64
            && oid
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()))
        .then(|| Self {
            oid: oid.to_owned(),
            size,
        })
    }

    fn path(&self) -> PathBuf {
        Path::new(&self.oid[..2])
            .join(&self.oid[2..4])
            .join(&self.oid)
    }
}

fn retain_lfs_media(
    checkout: &DiscardCheckout,
    source: &SourceObjects<'_>,
    storage: &Path,
    common: &Path,
    mut media: Vec<LfsPointer>,
    snapshot: &Snapshot<'_>,
) -> Result<(), ValidationError> {
    let local = checkout.common.path().join(storage).join("objects");
    let destination = common.join("lfs/objects");
    let directory = if let Ok(relative) = local.strip_prefix(checkout.common.path())
        && relative
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        match fs_safety::open_directory_beneath(&checkout.common, relative) {
            Ok(directory) => Some(directory),
            Err(error) if error.is_not_found() => None,
            Err(error) => return Err(discard_io(error)),
        }
    } else {
        open_optional_directory(&local)?
    };
    if let Some(directory) = directory {
        retain_media_in(&directory, &destination, &mut media, snapshot)?;
    }
    for store in &source.alternates {
        snapshot.check_cancelled()?;
        if media.is_empty() {
            return Ok(());
        }
        let parent = fs_safety::retained_parent_directory(store).map_err(discard_io)?;
        match fs_safety::open_directory_beneath(&parent, Path::new("lfs/objects")) {
            Ok(directory) => retain_media_in(&directory, &destination, &mut media, snapshot)?,
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(discard_io(error)),
        }
    }
    Ok(())
}

fn retain_media_in(
    directory: &fs_safety::Root,
    destination: &Path,
    media: &mut Vec<LfsPointer>,
    snapshot: &Snapshot<'_>,
) -> Result<(), ValidationError> {
    let mut remaining = Vec::new();
    for pointer in media.drain(..) {
        snapshot.check_cancelled()?;
        let path = pointer.path();
        let file = match fs_safety::open_beneath(directory, &path) {
            Ok(file) => file,
            Err(error) if error.is_not_found() => {
                remaining.push(pointer);
                continue;
            }
            Err(error) => return Err(discard_io(error)),
        };
        let metadata = file.metadata().map_err(discard_io)?;
        if metadata.is_file() && metadata.len() == pointer.size {
            snapshot.copy_file(file, &destination.join(path))?;
        } else {
            remaining.push(pointer);
        }
    }
    *media = remaining;
    Ok(())
}
