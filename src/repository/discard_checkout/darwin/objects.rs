use super::*;
use cagents_os::credentials::lines_without_credentials;
use std::os::unix::ffi::OsStringExt;

mod lfs;

pub(super) struct SourceObjects<'a> {
    primary: &'a fs_safety::Root,
    inherited: Option<OsString>,
    pack: CommandSpec,
    alternates: Vec<fs_safety::Root>,
    replacements: HashMap<Oid, Oid>,
}

impl<'a> SourceObjects<'a> {
    pub(super) fn new<E: ProcessExecutor>(
        checkout: &DiscardCheckout,
        service: &RepositoryService<E>,
        git: &CommandSpec,
        primary: &'a fs_safety::Root,
        config: &[u8],
        snapshot: &Snapshot<'_>,
    ) -> Result<Self, RepositoryError> {
        let inherited = std::env::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES");
        let alternates = alternate_roots(checkout, primary, inherited.as_deref(), snapshot)?;
        let replacements = replacement_objects(service, git, config, snapshot.cancellation)?;

        // pack-objects writes temporary files into the primary store and
        // visits tags to order its output. Give it a ref-empty repository on
        // scratch, while leaving Git to locate objects in the source stores.
        let pack_repo = snapshot.common.with_file_name("pack-repository");
        fs::create_dir_all(pack_repo.join("refs")).map_err(discard_io)?;
        fs::write(pack_repo.join("HEAD"), b"ref: refs/heads/discard\n").map_err(discard_io)?;
        let mut pack_config = fs::File::create_new(pack_repo.join("config")).map_err(discard_io)?;
        if let Some(format) = config_entries(config)
            .filter_map(|entry| entry.strip_prefix(b"extensions.objectformat\n"))
            .last()
        {
            write_config_entry(
                &mut pack_config,
                b"core.repositoryformatversion",
                Some(b"1"),
            )
            .map_err(discard_io)?;
            write_config_entry(&mut pack_config, b"extensions.objectformat", Some(format))
                .map_err(discard_io)?;
        }
        let alternate_paths = alternate_environment(std::iter::once(primary).chain(&alternates));
        let mut pack = git.clone();
        pack.arguments.clear();
        pack = pack
            .env("GIT_DIR", &pack_repo)
            .env("GIT_COMMON_DIR", &pack_repo)
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternate_paths);
        Ok(Self {
            primary,
            inherited,
            pack,
            alternates,
            replacements,
        })
    }

    fn read(&self, git: CommandSpec) -> CommandSpec {
        let command = git.env("GIT_OBJECT_DIRECTORY", self.primary.path());
        match &self.inherited {
            Some(alternates) => command.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternates),
            None => command,
        }
    }
}

fn alternate_environment<'a>(roots: impl Iterator<Item = &'a fs_safety::Root>) -> OsString {
    let mut bytes = Vec::new();
    for root in roots {
        if !bytes.is_empty() {
            bytes.push(b':');
        }
        bytes.push(b'"');
        for &byte in root.path().as_os_str().as_bytes() {
            match byte {
                b'\\' | b'"' => bytes.extend_from_slice(&[b'\\', byte]),
                _ => bytes.push(byte),
            }
        }
        bytes.push(b'"');
    }
    OsString::from_vec(bytes)
}

pub(super) fn run_read<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    command: &CommandSpec,
    cancellation: &CancellationToken,
) -> Result<ProcessOutput, RepositoryError> {
    let output = service.run_checked(command, cancellation)?;
    require_complete(output)
}

fn require_complete(output: ProcessOutput) -> Result<ProcessOutput, RepositoryError> {
    if output.stderr.is_empty() {
        Ok(output)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(discard_io(lines_without_credentials(stderr.trim())).into())
    }
}

pub(super) fn capture<E: ProcessExecutor>(
    checkout: &DiscardCheckout,
    service: &RepositoryService<E>,
    mut git: CommandSpec,
    source: &SourceObjects<'_>,
    config: &[u8],
    selection: &[PathSelection],
    snapshot: &Snapshot<'_>,
) -> Result<CommandSpec, RepositoryError> {
    let cancellation = snapshot.cancellation;
    let common = snapshot.common;
    let listing = read_options(git.clone()).args(["ls-files", "--stage", "-z"]);
    let selected = index_entries(
        service,
        &listing,
        &selection_pathspecs(selection),
        cancellation,
    )?;
    let selected: Vec<_> = selected
        .into_iter()
        .filter(|entry| entry.stage == 0 && entry.mode != GITLINK_MODE)
        .collect();

    // Git falls back to the index when an ancestor's .gitattributes cannot
    // be read from the worktree. In a merge it uses the stage-2 version.
    let mut attributes = HashSet::new();
    for entry in &selected {
        for dir in entry.path.as_path().ancestors().skip(1) {
            attributes.insert(RepoPath::parse(dir.join(".gitattributes")).map_err(discard_io)?);
        }
    }
    let attribute_paths: Vec<_> = attributes.iter().cloned().collect();
    let mut objects: HashSet<_> = selected.iter().map(|entry| entry.oid.clone()).collect();
    objects.extend(
        index_entries(service, &listing, &attribute_paths, cancellation)?
            .into_iter()
            .filter(|entry| {
                entry.mode != GITLINK_MODE
                    && matches!(entry.stage, 0 | 2)
                    && attributes.contains(&entry.path)
            })
            .map(|entry| entry.oid),
    );
    if let Some(tree) = attribute_tree(service, &source.read(git.clone()), config, cancellation)? {
        let tree_listing =
            source
                .read(git.clone())
                .args(["ls-tree", "-r", "-t", "-z", tree.as_str(), "--"]);
        for batch in bounded_pathspec_batches(&attribute_paths) {
            let command = tree_listing
                .clone()
                .args(batch.iter().map(RepoPath::as_os_str));
            let output = run_read(service, &command, cancellation)?;
            for entry in invalid_output(parse_tree_entries(&output.stdout), output)? {
                if entry.mode == 0o040_000
                    || attributes.contains(&entry.path) && entry.mode != GITLINK_MODE
                {
                    objects.insert(entry.oid);
                }
            }
        }
        // The resolved tree carries the same attributes without needing a
        // tag or commit just to peel it again after the source is gone.
        git = git.env("GIT_ATTR_SOURCE", tree.as_str());
        objects.insert(tree);
    }
    pack(service, source, &git, common, objects, cancellation)?;

    lfs::capture(checkout, service, git, source, config, &selected, snapshot)
}

fn attribute_tree<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    source: &CommandSpec,
    config: &[u8],
    cancellation: &CancellationToken,
) -> Result<Option<Oid>, RepositoryError> {
    let explicit = std::env::var_os("GIT_ATTR_SOURCE");
    let Some(treeish) = explicit.clone().or_else(|| {
        config_entries(config)
            .filter_map(|entry| entry.strip_prefix(b"attr.tree\n"))
            .last()
            .map(|tree| OsString::from_vec(tree.to_vec()))
    }) else {
        return Ok(None);
    };
    let resolve = source
        .clone()
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options"]);
    let command = resolve.clone().arg(treeish);
    let output = service.run(&command, cancellation)?;
    if output.exit_code == Some(1) && explicit.is_none() && output.stderr.is_empty() {
        return Ok(None);
    }
    if !output.success {
        return Err(git_failure(&command, output).into());
    }
    let oid = object_id(output.stdout.trim_ascii_end())?;
    let command = resolve.arg(format!("{}^{{tree}}", oid.as_str()));
    let output = service.run(&command, cancellation)?;
    if output.exit_code == Some(1) && explicit.is_none() && output.stderr.is_empty() {
        return Ok(None);
    }
    if !output.success {
        return Err(git_failure(&command, output).into());
    }
    Ok(Some(object_id(output.stdout.trim_ascii_end())?))
}

fn split_config(entry: &[u8]) -> (&[u8], Option<&[u8]>) {
    let mut fields = entry.splitn(2, |byte| *byte == b'\n');
    (fields.next().unwrap_or_default(), fields.next())
}

fn config_entries(config: &[u8]) -> impl Iterator<Item = &[u8]> {
    config.split(|byte| *byte == 0).skip(1).step_by(2)
}

pub(super) fn expand_sparse_index<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    git: CommandSpec,
    source: &SourceObjects<'_>,
    admin: &Path,
    index: &Path,
    snapshot: &Snapshot<'_>,
) -> Result<CommandSpec, RepositoryError> {
    let cancellation = snapshot.cancellation;
    // Git can expand the index before ls-files parses --sparse. Temporarily
    // give the private repository valid cone patterns and tell Git to keep
    // sparse directories even when paths outside the cone are present.
    let patterns = admin.join("info/sparse-checkout");
    fs::create_dir_all(patterns.parent().expect("sparse patterns have a parent"))
        .map_err(discard_io)?;
    fs::write(&patterns, b"/*\n").map_err(discard_io)?;
    let listing = read_options(git.clone())
        .args([
            "-c",
            "core.sparseCheckout=true",
            "-c",
            "core.sparseCheckoutCone=true",
            "-c",
            "index.sparse=true",
            "-c",
            "sparse.expectFilesOutsideOfPatterns=true",
            "ls-files",
            "--sparse",
            "--format=%(objectmode) %(objectname)",
        ])
        .output_limits(MAX_FILE_INVENTORY_OUTPUT_BYTES, DEFAULT_STDERR_LIMIT);
    let listing = listing.env("LC_ALL", "C");
    let output = without_cache_tree_diagnostics(service.run_checked(&listing, cancellation)?)?;
    fs::remove_file(&patterns).map_err(discard_io)?;
    let roots: Vec<_> = git_lines(&output.stdout)
        .filter_map(|line| line.strip_prefix(b"040000 "))
        .map(object_id)
        .collect::<Result<_, _>>()?;
    let git = git.args(["-c", "index.sparse=false"]);
    if roots.is_empty() {
        return Ok(git);
    }

    let mut input = Vec::new();
    for root in roots {
        writeln!(input, "{}", root.as_str()).map_err(discard_io)?;
    }
    let walk = read_options(git.clone())
        .args([
            "rev-list",
            "--objects",
            "--no-object-names",
            "--filter=blob:none",
            "--stdin",
        ])
        .stdin(input)
        .output_limits(MAX_FILE_INVENTORY_OUTPUT_BYTES, DEFAULT_STDERR_LIMIT);
    let output = service.run_checked(&source.read(walk.clone()), cancellation)?;
    let trees = git_lines(&output.stdout)
        .map(object_id)
        .collect::<Result<HashSet<_>, _>>()?;
    pack(service, source, &git, snapshot.common, trees, cancellation)?;
    // Verify the entire closure with the source disconnected. Git can report
    // index expansion errors without failing an ls-files command.
    run_read(service, &walk, cancellation)?;

    let modified = fs::metadata(index)
        .and_then(|meta| meta.modified())
        .map_err(discard_io)?;
    let expand = read_options(git.clone()).env("LC_ALL", "C").args([
        "-c",
        "advice.sparseIndexExpanded=false",
        "update-index",
        "--force-write-index",
    ]);
    let output = service.run_checked(&expand, cancellation)?;
    // Expansion verifies tree structure above. Rebuilding its optional
    // cache-tree may still report absent blobs, which the full index does
    // not need for either path membership or restoring another file.
    without_cache_tree_diagnostics(output)?;
    fs::File::open(index)
        .and_then(|file| file.set_times(fs::FileTimes::new().set_modified(modified)))
        .map_err(discard_io)?;
    Ok(git)
}

fn without_cache_tree_diagnostics(
    mut output: ProcessOutput,
) -> Result<ProcessOutput, RepositoryError> {
    if git_lines(&output.stderr).all(|line| line.starts_with(b"error: invalid object ")) {
        output.stderr.clear();
    }
    require_complete(output)
}

fn index_entries<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    listing: &CommandSpec,
    paths: &[RepoPath],
    cancellation: &CancellationToken,
) -> Result<Vec<IndexEntry>, RepositoryError> {
    let mut entries = Vec::new();
    for batch in bounded_pathspec_batches(paths) {
        let command = listing
            .clone()
            .arg("--")
            .args(batch.iter().map(RepoPath::as_os_str));
        let output = run_read(service, &command, cancellation)?;
        entries.extend(invalid_output(parse_index_entries(&output.stdout), output)?);
    }
    Ok(entries)
}

fn replacement_objects<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    git: &CommandSpec,
    config: &[u8],
    cancellation: &CancellationToken,
) -> Result<HashMap<Oid, Oid>, RepositoryError> {
    if std::env::var_os("GIT_NO_REPLACE_OBJECTS").is_some() {
        return Ok(HashMap::new());
    }
    if config_entries(config)
        .any(|entry| matches!(split_config(entry), (b"core.usereplacerefs", _)))
    {
        let setting = read_options(git.clone()).env_remove("GIT_CONFIG").args([
            "config",
            "--type=bool",
            "--get",
            "core.useReplaceRefs",
        ]);
        let output = service.run_checked(&setting, cancellation)?;
        if output.stdout == b"false\n" {
            return Ok(HashMap::new());
        }
    }
    let prefix = std::env::var_os("GIT_REPLACE_REF_BASE").unwrap_or_else(|| "refs/replace/".into());
    let output = service.run_checked(
        &read_options(git.clone())
            .env("GIT_REF_PARANOIA", "1")
            .args(["for-each-ref", "--format=%(refname) %(objectname)", "--"])
            .arg(&prefix),
        cancellation,
    )?;
    let mut replacements = HashMap::new();
    for line in git_lines(&output.stdout) {
        let Some(pair) = line.strip_prefix(prefix.as_bytes()) else {
            continue;
        };
        let (original, replacement) = split_once_space(pair);
        let Some(replacement) = replacement else {
            return Err(discard_io("invalid Git replacement ref").into());
        };
        if let Ok(original) = object_id(original) {
            replacements.insert(original, object_id(replacement)?);
        }
    }
    Ok(replacements)
}

fn pack<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    source: &SourceObjects<'_>,
    git: &CommandSpec,
    common: &Path,
    objects: HashSet<Oid>,
    cancellation: &CancellationToken,
) -> Result<(), RepositoryError> {
    if objects.is_empty() {
        return Ok(());
    }
    // pack-objects uses physical object IDs. Follow the captured replacement
    // refs here so Git can still apply them while restoring the private index.
    let mut input = Vec::new();
    for original in &objects {
        let mut oid = original;
        let mut depth = 0;
        while let Some(replacement) = source.replacements.get(oid) {
            depth += 1;
            if depth == 5 {
                return Err(discard_io("Git object replacement chain is too deep").into());
            }
            oid = replacement;
        }
        input.extend_from_slice(oid.as_str().as_bytes());
        input.push(b'\n');
    }
    let directory = common.join("objects/pack");
    fs::create_dir_all(&directory).map_err(discard_io)?;
    let command = source
        .pack
        .clone()
        .args(["pack-objects", "--quiet", "--window=0"])
        .arg(directory.join("pack"))
        .stdin(input);
    let output = service.run_checked(&command, cancellation)?;
    if output.stdout.is_empty() {
        return Err(discard_io("Git did not capture the selected objects").into());
    }
    for hash in git_lines(&output.stdout) {
        let oid = object_id(hash)?;
        let path = directory.join(format!("pack-{}.pack", oid.as_str()));
        // Git can read the source through a pathname only. Verify the packed
        // bytes against the object IDs before restore can use them.
        run_read(
            service,
            &read_options(git.clone())
                .args(["index-pack", "--verify"])
                .arg(path),
            cancellation,
        )?;
    }
    Ok(())
}

fn git_lines(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
}

fn object_id(bytes: &[u8]) -> Result<Oid, ValidationError> {
    Oid::parse_object(std::str::from_utf8(bytes).map_err(discard_io)?).map_err(discard_io)
}

fn open_optional_directory(path: &Path) -> Result<Option<fs_safety::Root>, ValidationError> {
    match path.canonicalize() {
        Ok(path) => fs_safety::Root::open(&path).map(Some).map_err(discard_io),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(discard_io(error)),
    }
}

fn alternate_roots(
    checkout: &DiscardCheckout,
    primary: &fs_safety::Root,
    inherited: Option<&OsStr>,
    snapshot: &Snapshot<'_>,
) -> Result<Vec<fs_safety::Root>, ValidationError> {
    let mut pending = Vec::new();
    for alternate in alternate_entries(inherited.unwrap_or_default().as_bytes(), b':')? {
        if let Some(root) = open_optional_directory(&checkout.root.path().join(alternate))? {
            pending.push(root);
        }
    }
    pending.extend(read_alternates(primary)?);
    // Git accepts alternate paths at depths 0 through 5.
    let mut pending: std::collections::VecDeque<_> =
        pending.into_iter().map(|store| (store, 0)).collect();
    let mut seen = HashSet::from([primary.path().to_owned()]);
    let mut roots = Vec::new();
    while let Some((store, depth)) = pending.pop_front() {
        if seen.insert(store.path().to_owned()) {
            snapshot.check_cancelled()?;
            if depth < 5 {
                pending.extend(
                    read_alternates(&store)?
                        .into_iter()
                        .map(|child| (child, depth + 1)),
                );
            }
            roots.push(store);
        }
    }
    Ok(roots)
}

fn read_alternates(store: &fs_safety::Root) -> Result<Vec<fs_safety::Root>, ValidationError> {
    let Some(mut file) = open_attribute_file(store, Path::new("info/alternates"))? else {
        return Ok(Vec::new());
    };
    if !file.metadata().map_err(discard_io)?.is_file() {
        return Err(discard_io("Git alternates must be a regular file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(discard_io)?;
    let mut roots = Vec::new();
    for path in alternate_entries(&bytes, b'\n')? {
        if let Some(root) = open_optional_directory(&admin_target(store, &path)?)? {
            roots.push(root);
        }
    }
    Ok(roots)
}

fn alternate_entries(mut bytes: &[u8], separator: u8) -> Result<Vec<PathBuf>, ValidationError> {
    let mut paths = Vec::new();
    while !bytes.is_empty() {
        let mut quoted = bytes.starts_with(b"\"");
        let mut escaped = false;
        let mut body = bytes.iter().copied().enumerate().skip(usize::from(quoted));
        let end = body
            .find_map(|(index, byte)| {
                if !quoted {
                    return (byte == separator).then_some(index);
                }
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quoted = false;
                }
                None
            })
            .unwrap_or(bytes.len());
        let record = &bytes[..end];
        if !record.is_empty() && !(separator == b'\n' && record.starts_with(b"#")) {
            paths.push(unquote_git_path(record)?);
        }
        bytes = bytes.get(end + 1..).unwrap_or_default();
    }
    Ok(paths)
}
