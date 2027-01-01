//! Install the instruction-only bundle through provider-native skill discovery.
//! Callers hold the account lifecycle lease across installation and child spawn.
use crate::agent::Provider;
use crate::digest::sha256_hex;
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

const CONTENT: &str = include_str!("../../assets/skills/cagents/SKILL.md");
const NAME: &str = "cagents";
const LEGACY_NAME: &str = "cagents-agents";
/// SHA-256 of every bundled `SKILL.md`, oldest first; the last entry is the
/// current [`CONTENT`]. An installed copy matching any entry is ours and
/// unedited, so it is upgraded in place; anything else is user content and is
/// never replaced. Append only: when `SKILL.md` changes, a test and
/// `scripts/check-bundled-assets` fail until its new hash is appended, which
/// keeps every earlier revision upgradable.
const BUNDLED: &[&str] = &[
    "246f4a5f0a2d614ccf3ff204a967bcacf99cac23d257ceed87a2d994802b12a4",
    "91ef5d665ff6c64fef61cb960a70b6432f3e5aeec91de41ea20b5fc9f81add53",
    "da0498ddc44bae2ae3ea33e0dc7f8965c4289cb555accfce353461c3f221b75a",
    "4f034514d3e8d56b99dfc9a9055edd046ef0977affdcb891c6eb539c0e545019",
    "34dcff6191a4c79016d79a045c2e00f3bdbc2ab6b97be1447860f03eb1022329",
    "f79a1c86a098d3429fbbebe252f767106f4f93b7fc5bf9600d0e6fe6f947a748",
    "bee21adf0c6b5ae616df0796715a268cd654e6b79feb3fb07ff90573e09a271d",
    "38be306eb9728263312f8697c9c5d3c2d5a036f0f7e4dadd7c8a5c0066d52c0c",
    "0840e9f16f610090a330927b673a63a990757e21c6608190cbee516ce23869c1",
    "3ea3fe70d72e6608a87cf1b0fc72a656ae4fd531e64bd3095d1aaf742221bccb",
    "5fd8a5c805a26f532980370eb0a42f9fa06f5faa8421c4035a10c18a2af8bb2a",
    "5480b4acaf7fdc4884abaab4bbceb3465859d5b993b8af14a3b21ab02349e2bf",
    "e05a572452f157e3addfbf78eb8333e28a1c3830638f0e566d02617e0ca23d38",
    "ced1bf0581de6fb603c760cd32a1b3558a00268134d2e64be23118d3b591361b",
    "b46e789d825f5b1c652340d78f3ff74611f2aa992560da82a1021a53a2f793c6",
    // #5797: browser panes can't be driven on macOS yet.
    "3db35d58e69af96255e56f847f14d1f6b11fb8e556c4598c5b39fe2545fcd77f",
    // #5823: a page taken from an agent warns until it loads anew.
    "d5a7304406f9bb5bb569c3be50298ea502f22033b0ff44297dba0d8a2dcf3625",
    // #6416: saved commands run only at the user's request.
    "832a0edf850ae484f75062c052e7ae52b1581b86f8c4289cd76b2eed089e75a6",
    // #6630: a pane moves to any open project's channel.
    "7899c1780aabf50350e887aa506e22ae8b5a7db8abeec6c13258e399723dbb2b",
    // #7049: account list and account info say where plans and allowances are.
    "2f2055140f4c9fbfaddb949d38e92b3cc614b770489d58737943e6fa285c02a3",
    // #7062: --account takes an account's name, email or email local part.
    "b0d5ea094fe477481259bfefa236d84ad634e72718bd2005229c128d9066e037",
    // #7377: listings show a page and say how to see the rest.
    "113f9f7ac43378d97d2567de4eff930877dc0f36d66c52319affeeb3f3c19b8e",
    // #7395: a hint continues on indented lines when long.
    "759f92c26bdbe0daab44c877ce540784ce1c276360f2fef45a25d587fdbb530c",
    // #7398: show a report as a page with `cagents artifact show`.
    "de10ea45aa04a78828f9aed13bb369a5ded2c036b9ff91f60c12756eb491d6ce",
    // #7704: with full approvals an agent arranges other sessions' panes.
    "0d300e80611bda013405c024f1638ab8590b9b38dfdeabdea2671e3344af438d",
    // #7807: agents name panes and channels under the person's names.
    "e251b277b25c44cc8e583819d5c08e347eb8eaeacc4f24cbc562ec27376b6a18",
    // #7855: agents start their own terminals and browser panes unless sandboxed.
    "6d4f0b67d1017279ab57fb0917d52a4302cb1f1134b09b116e04a81597921841",
    // #7860: agents open local files, upload any file and save downloads.
    "41f0efa882b4be3ea7a40e6854029758a9ab82c083cb55fe91b263ce91bf7afb",
    // #7837: the user can remove a name an agent gave.
    "453d433f4374a91a8f4fb08cb5fb7ade6927b9e7c7c9a2484891695f54fa1a80",
    // #7830: an owner changes its agent's model, effort and fast mode.
    "e837ae450bf90c88198f8cf83cbe05439da8096162706f73df5240b7e04cdc64",
    // #7828: agents open files in editor panes at a line.
    "114535c898dc9e0e5f5835430b8b351df81c7a3fb65dd146e424db465a4ba8ee",
    // #7829, #7831: agents arrange panes, channels and projects.
    "925fea6047711bae842d9c9e625c8903ad9346060c60e59ba9caf6ce87a1ea39",
    // #8934: agents read what was used with `cagents usage`.
    "65e5db57eb19910fcdf75d8f38ff288113c4d4ba5d388d8d03dd3b8fb0d89d23",
    // #7498: `work show` says which session holds a pull request.
    "53976c4b37868ff1cedd6f8cfaa2ce1559df3dfd176897537dc21a8d321e45f5",
    // The last answer shows the result, with pictures of a visible change.
    "afc4f004d39feb54edc41d2916148d603b20f229fd703d1f3b62fcd8520f5073",
    // A chat goes on when the agents it started end.
    "8adb1476f72c8690cc8225b13ef08a6df437d2e7b681d1b83cffa909e176be14",
    // #5542: a name an agent gives aims at about 30 characters.
    "2d472552eedca7a3747b99952a9beaa9d344161b7e430f89590ed4e8e9cd2086",
    // The description itself says to show pictures: agents that finish
    // ordinary work never open the skill.
    "3720056af233ab26970761c80fc7059b6c9f67223aad032047d7d4838e166ea4",
    // Agents end their work and wait for others as their user has them.
    "7dcd267d18f5daf66f5748b99aaa76d4200b33940b41719b03d5239de744f999",
    // An agent with full approvals may answer, stop and close any agent.
    "0418990a08033e1d2d80a93f1b4e0f765530a1a62760bc3e157a41cd0d9e6701",
    // #10887: a message that begins with `-` goes after `--`.
    "78875e586f94c08e323fdc4f988d53b90f784248904e26d4e2f2680716eaa0ae",
    // #8656: where a file opens for an agent without a pane of its own.
    "b801b079256801e74e932af6b2a21921ca24f66bacf98f1758e3e1ec6ec050a0",
    // #11496: the task from the session that started an agent is its own.
    "d7f7e7cee2a23b06e082a0b18bf317bcce899bb033047d5ccb797654e227119f",
    // A task for a working agent and a message for its turn are told apart.
    "ff73cefa05d9dae53fac6e43b04a38977f70152f4b92e4d01e38fcda860ef848",
    // #11534: model discovery, catalog-backed model resolution, and portable permissions.
    "8d5358c03b297639f9b576e009b472d3a743b4ffb5c92907f95159f1351fc487",
    // Agents set up the worktrees they make.
    "ceeba458c8a05c6cd4a1aa7413d3143dc6fa41f57423c08f47cc30e1eb492ddd",
    // The session that started an agent heads what it sends it as a task.
    "d387bad01665f66b1f184be1818c4371ab6085d7e1ee086c1cd9b42d51c20f7b",
    // Agents with full approvals resume any chat and type to other agents.
    "b13a1195c46b3f0a8e3a9c3b7456a00c03c6a1ac48d04b801f1b815f86213082",
    // #12302: transcript range and search flags in cagents skill.
    "ee449c7f173658b00753134b26866f6d5d802d06c23e5c21590b4a52c9c5298e",
];

/// Antigravity's plugin that gives an agent in a cagents terminal its
/// session's messages; see `terminal_hook`. Each file keeps its own
/// append-only hash list, as [`BUNDLED`] does.
const PLUGIN_MANIFEST: &str = include_str!("../../assets/antigravity-plugin/cagents/plugin.json");
const PLUGIN_MANIFEST_BUNDLED: &[&str] =
    &["7ae58c68f72968f2c9c7e18b85e84c500690c85593727d620436952d25f56047"];
const PLUGIN_HOOKS: &str = include_str!("../../assets/antigravity-plugin/cagents/hooks.json");
const PLUGIN_HOOKS_BUNDLED: &[&str] =
    &["8a1ba88dc5145132f580f6b050484a9664634d09ecf1d3979fbc6f9c75d22143"];
const PLUGIN_DELIVER: &str = include_str!("../../assets/antigravity-plugin/cagents/deliver");
const PLUGIN_DELIVER_BUNDLED: &[&str] =
    &["0ef6c8cd380885e7e03e3793f84643f9cefb929e7c356cfdb6516e155723c4a6"];
/// The plugin's files, its manifest last: Antigravity loads a plugin
/// directory with a manifest, so it never loads one only partly installed.
const PLUGIN: &[BundledFile] = &[
    BundledFile {
        name: "deliver",
        content: PLUGIN_DELIVER,
        previous: PLUGIN_DELIVER_BUNDLED,
        executable: true,
    },
    BundledFile {
        name: "hooks.json",
        content: PLUGIN_HOOKS,
        previous: PLUGIN_HOOKS_BUNDLED,
        executable: false,
    },
    BundledFile {
        name: "plugin.json",
        content: PLUGIN_MANIFEST,
        previous: PLUGIN_MANIFEST_BUNDLED,
        executable: false,
    },
];

/// One file cagents installs into a provider's configuration.
struct BundledFile {
    name: &'static str,
    content: &'static str,
    /// The hash of every revision bundled, the last being `content`'s.
    previous: &'static [&'static str],
    /// Installed runnable by its owner and readable by everyone, as a hook
    /// script must be.
    executable: bool,
}

/// Recognized copies of the retired cagents-agents skill, used only for cleanup.
const LEGACY_BUNDLED: &[&str] = &[
    // 0e2d75a / #437: the first bundled revision.
    "9305357e17ee29e04d13494dc2a86a066684c3c7952c4f1bd4a45c577350308b",
    // e0bf6c0 / #546: documents --reasoning-effort.
    "7213ff9f5c012409711c3183c82f4dbb5293cbb309251334f83efda7fb863b33",
    // #620: chooses between the harness and a hosted session; short handles.
    "6d81922a43f4a116c5ef9b55ab14fe1b6137f240037f88c31735e860653f4f57",
    // #621: messages between sessions.
    "95e462bbb60fe643b37cf76aacd642b87efa781c473f7723049e7f861b31b837",
    // #635: terminal commands change only the terminals a session controls.
    "0d7d6212da9aa810c004813d2d76b2f89233a77c4b40ba31ac737eeeb3bd09f5",
];
/// Larger than any bundled revision, so an oversized file is user content
/// without being read in full.
const READ_LIMIT: u64 = 1 << 20;

/// Install cagents' skill, and Antigravity's plugin, where the agent that
/// `provider` launches with `arguments` reads them; a shell, with no
/// provider, gets those of each agent it may run.
pub fn install(
    provider: Option<Provider>,
    arguments: &[String],
    environment: &BTreeMap<String, String>,
    cwd: &Path,
) {
    let Some(home) = environment
        .get("HOME")
        .map(|home| cwd.join(home))
        .filter(|home| home.is_dir())
    else {
        return;
    };
    if let Some(homes) = crate::account::home::Homes::installation() {
        for (provider, key) in selected_accounts(&homes, provider, arguments, environment, cwd) {
            if let Some(system) = crate::account::Account::system(provider).resolved_home() {
                share_with_account(&homes, provider, key, &system);
            }
        }
    }
    let antigravity = antigravity_config(provider, arguments, cwd, &home);
    for (root, create_root) in roots(provider, arguments, environment, cwd, &home) {
        #[cfg(any(test, feature = "test-support"))]
        if in_account_home(&root) {
            continue;
        }
        if let Err(error) = install_at(&root, create_root) {
            tracing::warn!(path = %root.join("skills").join(NAME).join("SKILL.md").display(), %error,
                "cannot install bundled agent skill; cagents --json agent remains available");
        }
        if antigravity
            .as_ref()
            .is_some_and(|(config, _)| *config == root)
            && let Err(error) = install_plugin(&root)
        {
            tracing::warn!(path = %root.join("plugins").join(NAME).display(), %error,
                "cannot install the plugin that gives Antigravity its messages; they wait in its inbox");
        }
    }
}

/// The managed accounts a launch selects, each provider in its own way.
fn selected_accounts(
    homes: &crate::account::home::Homes,
    provider: Option<Provider>,
    arguments: &[String],
    environment: &BTreeMap<String, String>,
    cwd: &Path,
) -> Vec<(Provider, uuid::Uuid)> {
    let antigravity = (provider == Some(Provider::Antigravity))
        .then(|| crate::agent::antigravity::selected_home(arguments).ok()?)
        .flatten();
    crate::account::Account::PROVIDERS
        .into_iter()
        .filter_map(crate::account::home_variable)
        .filter_map(|variable| environment.get(variable).map(Path::new))
        .chain(antigravity)
        .filter_map(|home| homes.managed_identity(&cwd.join(home)))
        .collect()
}

/// Adds to a managed account what it lacks of the reader's own. The caller
/// holds the account's launch lease, since adopting the reader's skills folder
/// replaces one that holds only what cagents put there.
fn share_with_account(
    homes: &crate::account::home::Homes,
    provider: Provider,
    key: uuid::Uuid,
    system: &Path,
) {
    let home = homes.path(provider, key);
    #[cfg(any(test, feature = "test-support"))]
    if in_account_home(&home) {
        return;
    }
    if !crate::account::home::share_missing(homes, provider, key, system) {
        return;
    }
    // Where cagents installs its own skill, which can come first.
    let skills = match provider {
        Provider::Claude => Some((home, system.to_owned())),
        Provider::Antigravity => Some((home.join("config"), system.join("config"))),
        Provider::Codex | Provider::Omp | Provider::Muse | Provider::OpenCode | Provider::Vibe => {
            None
        }
    };
    if let Some((root, system)) = skills
        && let Err(error) = share_managed_skills(&root, &system)
    {
        tracing::warn!(path = %root.display(), %error, "cannot share managed account skills");
    }
}

/// Adds to every account in the list what it lacks of the reader's own
/// instructions and skills. A folder that holds cagents' own skill is left
/// to the next launch, which holds the lease that takes.
pub fn share_with_accounts() -> io::Result<()> {
    let (Some(homes), Some(store)) = (
        crate::account::home::Homes::installation(),
        crate::account::registry::Store::installation(),
    ) else {
        return Ok(());
    };
    for account in store.load()?.accounts(Some(&homes)) {
        let Some((provider, key)) = account
            .resolved_home()
            .and_then(|home| homes.managed_identity(&home))
        else {
            continue;
        };
        #[cfg(any(test, feature = "test-support"))]
        if in_account_home(&homes.path(provider, key)) {
            continue;
        }
        if let Some(system) = crate::account::Account::system(provider).resolved_home() {
            crate::account::home::share_missing(&homes, provider, key, &system);
        }
    }
    Ok(())
}

/// Antigravity's plugin under `root`, a configuration root that exists.
/// Each file is installed, upgraded or kept as the skill is, so a file the
/// user edited, and the plugin with it, stays theirs.
fn install_plugin(root: &Path) -> io::Result<()> {
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "provider configuration root is absent",
        ));
    }
    let plugins = root.join("plugins");
    directory(&plugins)?;
    let plugin = plugins.join(NAME);
    directory(&plugin)?;
    for file in PLUGIN {
        match place(
            &plugin,
            file.name,
            file.content.as_bytes(),
            file.previous,
            file.executable,
        ) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                tracing::debug!(path = %plugin.join(file.name).display(), %error,
                    "preserving edited Antigravity plugin");
            }
            result => result?,
        }
    }
    Ok(())
}

/// Each configuration root `provider`'s skills are read from, beside whether
/// installing may create it. A shell lists Antigravity's only once it exists,
/// so launching one never warns about an agent the user has not set up.
fn roots(
    provider: Option<Provider>,
    arguments: &[String],
    environment: &BTreeMap<String, String>,
    cwd: &Path,
    home: &Path,
) -> Vec<(std::path::PathBuf, bool)> {
    let mut roots = Vec::new();
    if !matches!(provider, Some(Provider::Claude | Provider::Antigravity)) {
        // Codex and OMP document the user .agents skill provider, and Muse
        // loads its skills as the user's own (Muse 1.4.24's `muse skills
        // list` shows them with scope "user"). This remains under the
        // process HOME, including an explicitly overridden one.
        roots.push((home.join(".agents"), true));
    }
    roots.extend(antigravity_config(provider, arguments, cwd, home));
    if provider.is_none() || provider == Some(Provider::Claude) {
        let selected = environment
            .get("CLAUDE_CONFIG_DIR")
            .filter(|root| !root.is_empty());
        roots.push(match selected {
            Some(root) => (cwd.join(root), false),
            None => (home.join(".claude"), true),
        });
    }
    roots
}

/// The configuration root Antigravity reads its user skills and plugins
/// from, beside whether installing may create it, when `provider` may run it.
///
/// Antigravity reads `.agents/skills` only from the workspace up to its
/// repository root; a user's own are in its global configuration,
/// `~/.gemini/config/skills` (its own data is beside it, in
/// `~/.gemini/antigravity-cli`). An Antigravity agent gets the bundle there
/// before its first run; a shell that may run it later, only once that
/// configuration exists. `--gemini_dir` replaces `~/.gemini`, as an
/// account's own home does; Antigravity 1.5.25 then reads only that home's
/// `config`, and the home itself is never created here.
fn antigravity_config(
    provider: Option<Provider>,
    arguments: &[String],
    cwd: &Path,
    home: &Path,
) -> Option<(std::path::PathBuf, bool)> {
    match provider {
        None => {
            let config = home.join(".gemini").join("config");
            config.is_dir().then_some((config, false))
        }
        Some(Provider::Antigravity) => {
            match crate::agent::antigravity::selected_home(arguments) {
                Ok(Some(selected)) => {
                    let selected = cwd.join(selected);
                    selected.is_dir().then(|| (selected.join("config"), true))
                }
                Ok(None) => Some((home.join(".gemini").join("config"), true)),
                // Antigravity refuses a launch it cannot parse.
                Err(_) => None,
            }
        }
        Some(_) => None,
    }
}

/// An executable built with `test-support` can run with the developer's own
/// environment, `CLAUDE_CONFIG_DIR` included, where a library test process has
/// a home of its own. Only fixture roots outside the account's home may
/// receive the bundle; an account that cannot be looked up refuses every root.
#[cfg(any(test, feature = "test-support"))]
fn in_account_home(root: &Path) -> bool {
    use std::{ffi::CStr, os::unix::ffi::OsStrExt};
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut buffer = vec![0; 16 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: each pointer refers to live storage of the size given.
    let status = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            entry.as_mut_ptr(),
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if status != 0 || found.is_null() {
        return true;
    }
    // SAFETY: a found entry is initialized and its strings live in `buffer`.
    let directory = unsafe { CStr::from_ptr(entry.assume_init_ref().pw_dir) };
    let account = Path::new(std::ffi::OsStr::from_bytes(directory.to_bytes()));
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
    canonical(root).starts_with(canonical(account))
}

fn install_at(root: &Path, create_root: bool) -> io::Result<()> {
    let result = match install_bundle(root, create_root, CONTENT.as_bytes(), BUNDLED) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            // A personal replacement is expected, not an installation failure.
            tracing::debug!(path = %root.join("skills").join(NAME).join("SKILL.md").display(), %error,
                "preserving personal agent skill");
            Ok(())
        }
        result => result,
    };
    // A personal cagents skill takes precedence over our fallback bundle, but
    // must not prevent retirement of the old bundle beside it.
    if root.is_dir() {
        retire_legacy(root)?;
    }
    result
}

/// Remove only the instruction file and directory we installed. Links, edits,
/// hard links, and directories with additional resources belong to the user.
fn retire_legacy(root: &Path) -> io::Result<()> {
    retire_bundle(root, LEGACY_NAME, LEGACY_BUNDLED)
}

/// Older homes may have been created before personal skills existed. Adopt the
/// live directory at launch once it exists, only when the account has no skills
/// of its own beyond recognized fallback bundles. Never retarget existing links,
/// but drop ours to a skill or folder that is gone, which would keep out the
/// bundle too. A linked `root` is somebody else's folder, and is left as it is.
fn share_managed_skills(root: &Path, system: &Path) -> io::Result<()> {
    let system = std::path::absolute(system)?;
    let source = system.join("skills");
    let destination = root.join("skills");
    if !fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_dir()) {
        return Ok(());
    }
    if !source.is_dir() {
        crate::account::home::remove_dead_link(&destination, &source)?;
        // Keep the fallback installed while the reader's folder is gone.
        return crate::account::home::link_each_skill(&source, root, |skill| {
            Ok(skill.file_name() == Some(NAME.as_ref())
                && bundle_metadata(skill, BUNDLED)?.is_some())
        });
    }
    if !crate::account::home::is_shareable(&source, root)
        || root.canonicalize()? == system.canonicalize()?
    {
        return Ok(());
    }
    match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.is_dir() => {
            retire_legacy(root)?;
            retire_bundle(root, NAME, BUNDLED)?;
            match fs::remove_dir(&destination) {
                Ok(()) => {}
                // Hidden entries may be all that is left, and stay.
                Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {
                    return crate::account::home::link_each_skill(&source, root, |_| Ok(false));
                }
                Err(error) => return Err(error),
            }
        }
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::os::unix::fs::symlink(source, destination)
}

/// The directory and file of an unedited bundle, when nothing else is there.
fn bundle_metadata(
    skill: &Path,
    hashes: &[&str],
) -> io::Result<Option<(fs::Metadata, fs::Metadata)>> {
    let metadata = match fs::symlink_metadata(skill) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_dir() {
        return Ok(None);
    }
    let directory_metadata = metadata;
    let entries = fs::read_dir(skill)?.collect::<io::Result<Vec<_>>>()?;
    if entries.len() != 1 || entries[0].file_name() != "SKILL.md" {
        return Ok(None);
    }
    let destination = skill.join("SKILL.md");
    let (content, metadata) = match read_regular(&destination, libc::O_NOFOLLOW) {
        Ok(value) => value,
        Err(error)
            if error.raw_os_error() == Some(libc::ELOOP)
                || error.kind() == io::ErrorKind::AlreadyExists =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if metadata.nlink() != 1 || !hashes.contains(&sha256(&content).as_str()) {
        return Ok(None);
    }
    Ok(Some((directory_metadata, metadata)))
}

fn retire_bundle(root: &Path, name: &str, hashes: &[&str]) -> io::Result<()> {
    let skill = root.join("skills").join(name);
    let Some((directory_metadata, metadata)) = bundle_metadata(&skill, hashes)? else {
        return Ok(());
    };
    let destination = skill.join("SKILL.md");
    // As with upgrades, narrow the window for a user edit or replacement
    // after the hash check. The launch lease serializes cagents launches, but
    // does not serialize edits made by the user.
    let current_directory = fs::symlink_metadata(&skill)?;
    let current = fs::symlink_metadata(&destination)?;
    if !current_directory.is_dir()
        || (current_directory.dev(), current_directory.ino())
            != (directory_metadata.dev(), directory_metadata.ino())
        || !current.is_file()
        || current.nlink() != 1
        || (
            current.dev(),
            current.ino(),
            current.len(),
            current.mtime(),
            current.mtime_nsec(),
            current.ctime(),
            current.ctime_nsec(),
        ) != (
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    {
        return Err(preserved("changed during retirement"));
    }
    fs::remove_file(destination)?;
    fs::remove_dir(skill)
}

fn install_bundle(
    root: &Path,
    create_root: bool,
    content: &[u8],
    previous: &[&str],
) -> io::Result<()> {
    if create_root {
        // A root inside a provider's own directory, as Antigravity's
        // `~/.gemini/config` is, may come before the provider's first run.
        if let Some(parent) = root.parent() {
            directory(parent)?;
        }
        directory(root)?;
    }
    // Never create a selected account root. Account removal cannot be undone
    // by skill installation, including a missing linked configuration directory.
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "provider configuration root is absent",
        ));
    }
    let skills = root.join("skills");
    directory(&skills)?;
    let skill = skills.join(NAME);
    directory(&skill)?;
    place(&skill, "SKILL.md", content, previous, false)
}

/// Installs `content` as `name` in `parent`, upgrading an unedited earlier
/// revision, one of `previous`, and keeping anything else.
fn place(
    parent: &Path,
    name: &str,
    content: &[u8],
    previous: &[&str],
    executable: bool,
) -> io::Result<()> {
    let destination = parent.join(name);
    match read_regular(&destination, 0) {
        Ok((existing, _)) if existing == content => return Ok(()),
        Ok(_) => return upgrade(parent, &destination, content, previous),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut pending = tempfile::NamedTempFile::new_in(parent)?;
    pending.write_all(content)?;
    if executable {
        pending
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    pending.as_file().sync_all()?;
    match pending.persist_noclobber(&destination) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            // Two simultaneous launches may install the identical bundle.
            if fs::read(&destination)? == content {
                Ok(())
            } else {
                Err(error.error)
            }
        }
        Err(error) => Err(error.error),
    }
}

/// Replaces an unedited earlier bundle, and nothing else.
///
/// The hash allowlist is the guard: only a byte-exact earlier bundle, which
/// cagents itself wrote, is replaced. The provider root and its `skills`
/// directory may be links, as users commonly link them into dotfiles. A linked
/// `cagents` directory or `SKILL.md` is a deliberately managed copy of
/// this skill, so its target is never written even when it holds an earlier
/// bundle. The link checks are path-based, so a link swapped in between them
/// and the rename is not detected; the tree belongs to the daemon's user.
fn upgrade(skill: &Path, destination: &Path, content: &[u8], previous: &[&str]) -> io::Result<()> {
    if !fs::symlink_metadata(skill)?.file_type().is_dir() {
        return Err(preserved("directory is a symbolic link"));
    }
    let (existing, metadata) = read_regular(destination, libc::O_NOFOLLOW).map_err(|error| {
        match error.raw_os_error() {
            Some(libc::ELOOP) => preserved("is a symbolic link"),
            _ => error,
        }
    })?;
    if !previous.contains(&sha256(&existing).as_str()) {
        return Err(preserved(
            "differs from every bundled version and may be user-edited",
        ));
    }
    // A second hard link is another managed copy that a rename would detach.
    if metadata.nlink() > 1 {
        return Err(preserved("has another hard link"));
    }
    // Rename within the skill directory is atomic: a provider reading the
    // skill concurrently sees either the complete old or new revision.
    let mut pending = tempfile::NamedTempFile::new_in(skill)?;
    pending.write_all(content)?;
    pending
        .as_file()
        .set_permissions(fs::Permissions::from_mode(
            metadata.permissions().mode() & 0o7777,
        ))?;
    pending.as_file().sync_all()?;
    // Narrow the window for an in-place edit made since the hash was checked.
    let current = fs::symlink_metadata(destination)?;
    if (
        current.ino(),
        current.len(),
        current.mtime(),
        current.mtime_nsec(),
    ) != (
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
    ) {
        return Err(preserved("changed during the upgrade"));
    }
    pending.persist(destination).map_err(|error| error.error)?;
    // The rename has happened; directory durability is best effort and must
    // not report a completed upgrade as a failed installation.
    if let Err(error) = fs::File::open(skill).and_then(|directory| directory.sync_all()) {
        tracing::debug!(%error, path = %skill.display(), "cannot sync upgraded skill directory");
    }
    Ok(())
}

fn preserved(reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("existing skill {reason}; preserving it"),
    )
}

/// Reads at most [`READ_LIMIT`] + 1 bytes of a regular file. O_NONBLOCK keeps
/// a FIFO from stalling the launch; the descriptor's own metadata decides.
fn read_regular(path: &Path, flags: libc::c_int) -> io::Result<(Vec<u8>, fs::Metadata)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | flags)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(preserved("is not a regular file"));
    }
    let mut content = Vec::new();
    file.take(READ_LIMIT + 1).read_to_end(&mut content)?;
    Ok((content, metadata))
}

fn sha256(content: &[u8]) -> String {
    sha256_hex(content)
}

fn directory(path: &Path) -> io::Result<()> {
    match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        // Not a replacement of the person's, which "already exists" stands for.
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                && fs::metadata(path)
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} is a link that leads nowhere", path.display()),
            ))
        }
        Err(error) => Err(error),
    }
}

/// The runtime directory entry naming the directory of the CLI paired with
/// the daemon that holds that directory's lease.
///
/// A launched session's `PATH` names this entry rather than the daemon's
/// version directory. Its provider process can outlive the daemon, carried
/// across an update, and must then run the CLI of the daemon that serves it.
const SERVING_CLI: &str = "bin";

/// The directory of this executable, when it holds the paired CLI.
fn paired_directory() -> Option<std::path::PathBuf> {
    let executable = crate::process::current_executable().ok()?;
    let directory = executable.parent()?;
    directory
        .join("cagents")
        .is_file()
        .then(|| directory.to_owned())
}

/// Points the runtime directory's [`SERVING_CLI`] entry at this daemon's
/// paired CLI. Only the daemon holding the runtime lease calls this, before it
/// launches anything. Without a paired CLI the entry is removed, so a carried
/// session finds its CLI on the rest of its `PATH` rather than an older one.
pub fn publish_serving_cli(runtime: &Path) -> io::Result<()> {
    publish_serving_cli_at(runtime, paired_directory().as_deref())
}

fn publish_serving_cli_at(runtime: &Path, paired: Option<&Path>) -> io::Result<()> {
    let entry = runtime.join(SERVING_CLI);
    let Some(paired) = paired else {
        return match fs::symlink_metadata(&entry) {
            Ok(metadata) if metadata.file_type().is_symlink() => fs::remove_file(&entry),
            _ => Ok(()),
        };
    };
    let staged = runtime.join(format!(".{SERVING_CLI}.{}", std::process::id()));
    match fs::remove_file(&staged) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::os::unix::fs::symlink(paired, &staged)?;
    // Renaming replaces an earlier daemon's link, or a stray file, in one
    // step; a directory in its place is refused.
    fs::rename(&staged, &entry).inspect_err(|_| {
        let _ = fs::remove_file(&staged);
    })
}

/// Use the CLI paired with the serving daemon, without persisting the
/// installation path into user-authored recipes or replacing the rest of
/// their PATH.
pub fn matched_path(current: Option<&str>) -> Option<String> {
    let paired = paired_directory()?;
    matched_path_with(&paired, serving_entry().as_deref(), current)
}

/// The CLI paired with the serving daemon, where a launched session's `PATH`
/// finds it first; see [`matched_path`]. `None` without a paired CLI.
pub fn serving_cli() -> Option<std::path::PathBuf> {
    let paired = paired_directory()?;
    Some(serving_directory(&paired, serving_entry().as_deref()).join("cagents"))
}

fn serving_entry() -> Option<std::path::PathBuf> {
    crate::daemon::RuntimePaths::discover()
        .ok()
        .map(|paths| paths.directory.join(SERVING_CLI))
}

/// The directory a launched session finds its CLI in: the runtime
/// directory's [`SERVING_CLI`] entry while it names `paired`, or `paired`.
fn serving_directory<'a>(paired: &'a Path, serving: Option<&'a Path>) -> &'a Path {
    // The entry is used only while it names this daemon's own CLI; a link
    // this daemon did not publish says nothing about what serves its socket.
    serving
        .filter(|entry| {
            fs::canonicalize(entry)
                .ok()
                .zip(fs::canonicalize(paired).ok())
                .is_some_and(|(entry, paired)| entry == paired)
        })
        .unwrap_or(paired)
}

fn matched_path_with(
    paired: &Path,
    serving: Option<&Path>,
    current: Option<&str>,
) -> Option<String> {
    let serving = Some(serving_directory(paired, serving)).filter(|first| *first != paired);
    let first = serving.unwrap_or(paired);
    let mut paths = vec![first.to_owned()];
    paths.extend(
        std::env::split_paths(current.unwrap_or_default())
            .filter(|path| path != paired && Some(path.as_path()) != serving),
    );
    std::env::join_paths(paths).ok()?.into_string().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launched_path_follows_the_daemon_that_serves_the_runtime_directory() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path().join("runtime");
        let older = directory.path().join("versions/older/bin");
        let newer = directory.path().join("versions/newer/bin");
        for path in [&runtime, &older, &newer] {
            fs::create_dir_all(path).unwrap();
        }
        let entry = runtime.join(SERVING_CLI);
        let user = "/usr/local/bin:/usr/bin";

        // Before any daemon published the entry, the daemon's own directory leads.
        let path = matched_path_with(&older, Some(&entry), Some(user)).unwrap();
        assert_eq!(path, format!("{}:{user}", older.display()));

        publish_serving_cli_at(&runtime, Some(&older)).unwrap();
        let launched = matched_path_with(&older, Some(&entry), Some(user)).unwrap();
        assert_eq!(launched, format!("{}:{user}", entry.display()));
        assert_eq!(
            fs::canonicalize(&entry).unwrap(),
            fs::canonicalize(&older).unwrap()
        );

        // The next daemon replaces the entry, and the session launched above
        // now resolves its CLI to that daemon's.
        publish_serving_cli_at(&runtime, Some(&newer)).unwrap();
        assert_eq!(
            fs::canonicalize(&entry).unwrap(),
            fs::canonicalize(&newer).unwrap()
        );
        assert!(
            fs::read_dir(&runtime).unwrap().count() == 1,
            "the staged link is renamed into place"
        );
        // A relaunch keeps a single leading entry rather than accumulating them.
        let relaunched = matched_path_with(&newer, Some(&entry), Some(&launched)).unwrap();
        assert_eq!(relaunched, format!("{}:{user}", entry.display()));
        // A daemon that did not publish the entry does not trust it.
        let path = matched_path_with(&older, Some(&entry), Some(&launched)).unwrap();
        assert_eq!(
            path,
            format!("{}:{}:{user}", older.display(), entry.display())
        );

        // A daemon without a paired CLI withdraws the entry, so a carried
        // session falls through to the rest of its PATH.
        publish_serving_cli_at(&runtime, None).unwrap();
        assert!(fs::symlink_metadata(&entry).is_err());
        publish_serving_cli_at(&runtime, None).unwrap();

        // Something other than a link in its place is never replaced.
        fs::create_dir(&entry).unwrap();
        assert!(publish_serving_cli_at(&runtime, Some(&newer)).is_err());
        publish_serving_cli_at(&runtime, None).unwrap();
        assert!(entry.is_dir());
        assert_eq!(fs::read_dir(&runtime).unwrap().count(), 1);
    }

    #[cfg(feature = "ui")]
    #[test]
    fn installed_bundle_is_discovered_by_each_native_provider_catalog() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let environment =
            BTreeMap::from([("HOME".into(), directory.path().to_str().unwrap().into())]);
        // Agents run only as native chat. An ACP agent lists its own
        // commands to the conversation rather than through this catalogue;
        // where it finds the bundle is checked below.
        for provider in Provider::ALL
            .into_iter()
            .filter(|p| p.has_native_chat() && !p.speaks_acp())
        {
            install(Some(provider), &[], &environment, directory.path());
            let launch = crate::chat::Launch {
                provider,
                session_id: None,
                recipe: crate::model::LaunchRecipe {
                    program: provider.executable().into(),
                    arguments: Vec::new(),
                    working_directory: directory.path().to_owned(),
                    environment: environment.clone(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            };
            let skills = crate::chat::skills::discover(&launch);
            assert!(
                skills.iter().any(|skill| skill.name == NAME),
                "missing {provider:?} bundle: {skills:?}"
            );
        }
    }

    #[test]
    fn native_locations_follow_process_home_and_selected_claude_account() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let home = directory.path().join("other-home");
        let selected = directory.path().join("selected-claude");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&selected).unwrap();
        let environment = BTreeMap::from([
            ("HOME".into(), home.to_str().unwrap().into()),
            (
                "CLAUDE_CONFIG_DIR".into(),
                selected.to_str().unwrap().into(),
            ),
        ]);
        install(Some(Provider::Claude), &[], &environment, directory.path());
        assert_eq!(
            std::fs::read_to_string(selected.join("skills/cagents/SKILL.md")).unwrap(),
            CONTENT
        );
        assert!(!home.join(".claude").exists());
        assert!(!home.join(".agents").exists());
        for provider in [Provider::Codex, Provider::Omp] {
            install(Some(provider), &[], &environment, directory.path());
        }
        assert_eq!(
            std::fs::read_to_string(home.join(".agents/skills/cagents/SKILL.md")).unwrap(),
            CONTENT
        );
    }

    #[test]
    fn each_acp_agent_gets_the_bundle_where_it_reads_user_skills() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let environment = BTreeMap::from([("HOME".into(), home.to_str().unwrap().into())]);
        let agents = home.join(".agents/skills/cagents/SKILL.md");
        let antigravity = home.join(".gemini/config/skills/cagents/SKILL.md");

        // Even before Antigravity has first run, and never in `~/.agents`,
        // which it does not read.
        install(
            Some(Provider::Antigravity),
            &[],
            &environment,
            directory.path(),
        );
        assert_eq!(std::fs::read_to_string(&antigravity).unwrap(), CONTENT);
        assert!(!home.join(".agents").exists());

        // Muse loads `~/.agents/skills` as the user's own skills.
        install(Some(Provider::Muse), &[], &environment, directory.path());
        assert_eq!(std::fs::read_to_string(&agents).unwrap(), CONTENT);
    }

    #[test]
    fn antigravity_gets_its_plugin_beside_the_skill() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let environment = BTreeMap::from([("HOME".into(), home.to_str().unwrap().into())]);
        let plugin = home.join(".gemini/config/plugins/cagents");
        install(
            Some(Provider::Antigravity),
            &[],
            &environment,
            directory.path(),
        );
        for file in PLUGIN {
            assert_eq!(
                std::fs::read_to_string(plugin.join(file.name)).unwrap(),
                file.content
            );
        }
        let mode = |name| {
            fs::metadata(plugin.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("deliver"), 0o755);
        // The hooks name the script by the path Antigravity accepts for a
        // plugin's own command, and the script by the event.
        let hooks: serde_json::Value = serde_json::from_str(PLUGIN_HOOKS).unwrap();
        for event in ["SessionStart", "PreInvocation", "Stop"] {
            assert_eq!(
                hooks["cagents"][event][0]["command"],
                format!("./deliver {event}")
            );
        }

        // An edited file stays, and so does the rest of the plugin.
        std::fs::write(plugin.join("hooks.json"), "{}").unwrap();
        std::fs::remove_file(plugin.join("deliver")).unwrap();
        install(
            Some(Provider::Antigravity),
            &[],
            &environment,
            directory.path(),
        );
        assert_eq!(
            std::fs::read_to_string(plugin.join("hooks.json")).unwrap(),
            "{}"
        );
        assert_eq!(
            std::fs::read_to_string(plugin.join("deliver")).unwrap(),
            PLUGIN_DELIVER
        );

        // No other agent gets it, nor a Claude configuration named `config`.
        let claude = directory.path().join("config");
        std::fs::create_dir(&claude).unwrap();
        let claude_environment = BTreeMap::from([
            ("HOME".into(), home.to_str().unwrap().into()),
            ("CLAUDE_CONFIG_DIR".into(), claude.to_str().unwrap().into()),
        ]);
        install(
            Some(Provider::Claude),
            &[],
            &claude_environment,
            directory.path(),
        );
        assert!(!claude.join("plugins").exists());
    }

    #[test]
    fn a_selected_antigravity_home_gets_the_bundle_in_its_own_configuration() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let home = directory.path().join("home");
        let selected = directory.path().join("account");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&selected).unwrap();
        let environment = BTreeMap::from([("HOME".into(), home.to_str().unwrap().into())]);
        let arguments = [
            crate::agent::antigravity::HOME_OPTION.to_owned(),
            selected.to_str().unwrap().to_owned(),
        ];
        install(
            Some(Provider::Antigravity),
            &arguments,
            &environment,
            directory.path(),
        );
        assert_eq!(
            std::fs::read_to_string(selected.join("config/skills/cagents/SKILL.md")).unwrap(),
            CONTENT
        );
        assert!(
            selected
                .join("config/plugins/cagents/plugin.json")
                .is_file()
        );
        assert!(!home.join(".gemini").exists());

        // A removed account's home is never made again.
        let removed = directory.path().join("removed");
        let arguments = [
            crate::agent::antigravity::HOME_OPTION.to_owned(),
            removed.to_str().unwrap().to_owned(),
        ];
        install(
            Some(Provider::Antigravity),
            &arguments,
            &environment,
            directory.path(),
        );
        assert!(!removed.exists());
    }

    #[test]
    fn plugin_revision_hashes_are_recorded() {
        for file in PLUGIN {
            let actual = sha256(file.content.as_bytes());
            assert_eq!(
                file.previous.last(),
                Some(&actual.as_str()),
                "Antigravity's plugin file {} changed. Append {actual} to its hash \
                 list and keep every earlier entry, so installed copies of them upgrade",
                file.name
            );
        }
    }

    #[test]
    fn a_shell_lists_only_roots_it_can_install_into() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let environment = BTreeMap::from([("HOME".into(), home.to_str().unwrap().into())]);
        // Each root left uncreated must already be there, or installing into
        // it fails and every terminal launch warns.
        let installable = || {
            roots(None, &[], &environment, directory.path(), &home)
                .into_iter()
                .all(|(root, create)| create || install_at(&root, false).is_ok())
        };
        assert!(installable());
        std::fs::create_dir(home.join(".gemini")).unwrap();
        assert!(installable());
        std::fs::create_dir(home.join(".gemini/config")).unwrap();
        assert!(
            roots(None, &[], &environment, directory.path(), &home)
                .contains(&(home.join(".gemini/config"), false))
        );
        assert!(installable());
    }

    #[test]
    fn a_shell_gets_antigravity_s_bundle_only_once_it_is_set_up() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let environment = BTreeMap::from([("HOME".into(), home.to_str().unwrap().into())]);
        install(None, &[], &environment, directory.path());
        assert!(!home.join(".gemini").exists());
        // Set up, but without a configuration directory yet: a shell never
        // creates one.
        std::fs::create_dir(home.join(".gemini")).unwrap();
        install(None, &[], &environment, directory.path());
        assert!(!home.join(".gemini/config").exists());
        std::fs::create_dir(home.join(".gemini/config")).unwrap();
        install(None, &[], &environment, directory.path());
        assert_eq!(
            std::fs::read_to_string(home.join(".gemini/config/skills/cagents/SKILL.md")).unwrap(),
            CONTENT
        );
    }

    #[test]
    fn user_content_is_preserved_and_removed_account_is_never_recreated() {
        let directory = crate::test_fixture::tempdir().unwrap();
        install_at(directory.path(), false).unwrap();
        let path = directory.path().join("skills/cagents/SKILL.md");
        std::fs::write(&path, "user-authored skill").unwrap();
        install_at(directory.path(), false).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "user-authored skill"
        );
        let removed = directory.path().join("removed");
        assert!(install_at(&removed, false).is_err());
        assert!(!removed.exists());
    }

    #[test]
    fn bundled_revision_hashes_are_recorded() {
        let actual = sha256(CONTENT.as_bytes());
        assert_eq!(
            BUNDLED.last(),
            Some(&actual.as_str()),
            "assets/skills/cagents/SKILL.md changed. Append {actual} to BUNDLED \
             and keep every earlier entry, so installed copies of them upgrade"
        );
        for (index, hash) in BUNDLED.iter().enumerate() {
            assert!(
                hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "{hash} is not a lowercase SHA-256"
            );
            assert!(!BUNDLED[..index].contains(hash), "{hash} is repeated");
        }
    }

    const LEGACY: &[u8] = include_bytes!("../../fixtures/skills/retired-cagents-agents.md");

    fn legacy(root: &Path) -> std::path::PathBuf {
        let skill = root.join("skills").join(LEGACY_NAME);
        fs::create_dir_all(&skill).unwrap();
        let path = skill.join("SKILL.md");
        fs::write(&path, LEGACY).unwrap();
        path
    }

    #[test]
    fn managed_skills_adopt_late_personal_directory_and_follow_future_edits() {
        for previous in ["missing", "empty", "legacy", "current", "both"] {
            let directory = crate::test_fixture::tempdir().unwrap();
            let root = directory.path().join("account");
            let system = directory.path().join("system");
            fs::create_dir(&root).unwrap();
            share_managed_skills(&root, &system).unwrap();
            assert!(!root.join("skills").exists());
            match previous {
                "missing" => {}
                "empty" => fs::create_dir(root.join("skills")).unwrap(),
                "legacy" => {
                    legacy(&root);
                }
                "current" => install_at(&root, false).unwrap(),
                "both" => {
                    install_at(&root, false).unwrap();
                    legacy(&root);
                }
                _ => unreachable!(),
            }
            let personal = system.join("skills/cagents/SKILL.md");
            fs::create_dir_all(personal.parent().unwrap()).unwrap();
            fs::write(&personal, b"personal revision one").unwrap();
            share_managed_skills(&root, &system).unwrap();
            assert_eq!(
                fs::read_link(root.join("skills")).unwrap(),
                system.join("skills"),
                "{previous}"
            );
            fs::write(&personal, b"personal revision two").unwrap();
            assert_eq!(
                fs::read(installed(&root)).unwrap(),
                b"personal revision two"
            );
            share_managed_skills(&root, &system).unwrap();
        }
    }

    #[test]
    fn a_hidden_file_in_a_managed_skills_folder_stays_and_keeps_no_skill_out() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let root = directory.path().join("account");
        let system = directory.path().join("system");
        fs::create_dir(&root).unwrap();
        install_at(&root, false).unwrap();
        fs::write(root.join("skills/.DS_Store"), b"finder").unwrap();
        let add = |name: &str| {
            let skill = system.join("skills").join(name).join("SKILL.md");
            fs::create_dir_all(skill.parent().unwrap()).unwrap();
            fs::write(skill, name).unwrap();
        };
        // A launch shares, then installs the bundle, each time.
        for name in ["solve", "late"] {
            add(name);
            share_managed_skills(&root, &system).unwrap();
            install_at(&root, false).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("skills").join(name).join("SKILL.md")).unwrap(),
                name
            );
            assert_eq!(fs::read(installed(&root)).unwrap(), CONTENT.as_bytes());
        }
        assert_eq!(fs::read(root.join("skills/.DS_Store")).unwrap(), b"finder");
        assert!(!installed(&system).exists());

        // The fallback is our own. It neither prevents dead links from
        // going away nor needs replacing while the reader's folder is gone.
        let bundle = fs::File::open(installed(&root)).unwrap();
        fs::rename(system.join("skills"), system.join("away")).unwrap();
        for _ in 0..2 {
            share_managed_skills(&root, &system).unwrap();
            install_at(&root, false).unwrap();
            for name in ["solve", "late"] {
                assert_eq!(
                    fs::symlink_metadata(root.join("skills").join(name))
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::NotFound
                );
            }
            assert_eq!(
                fs::metadata(installed(&root)).unwrap().ino(),
                bundle.metadata().unwrap().ino()
            );
        }
        fs::rename(system.join("away"), system.join("skills")).unwrap();
        share_managed_skills(&root, &system).unwrap();
        install_at(&root, false).unwrap();
        assert!(root.join("skills/solve/SKILL.md").is_file());
        // Once edited, the fallback makes this folder the account's own.
        fs::write(installed(&root), b"my instructions").unwrap();
        fs::rename(system.join("skills"), system.join("away")).unwrap();
        share_managed_skills(&root, &system).unwrap();
        assert_eq!(fs::read(installed(&root)).unwrap(), b"my instructions");
        assert_eq!(
            fs::read_link(root.join("skills/solve")).unwrap(),
            system.join("skills/solve")
        );
    }

    #[test]
    fn an_account_keeps_the_bundle_while_the_readers_skills_are_gone() {
        for hidden_file in [false, true] {
            let directory = crate::test_fixture::tempdir().unwrap();
            let root = directory.path().join("account");
            let system = directory.path().join("system");
            fs::create_dir_all(root.join("skills")).unwrap();
            if hidden_file {
                fs::write(root.join("skills/.DS_Store"), b"finder").unwrap();
            }
            let personal = installed(&system);
            fs::create_dir_all(personal.parent().unwrap()).unwrap();
            fs::write(&personal, b"personal").unwrap();
            let launch = || {
                share_managed_skills(&root, &system).unwrap();
                install_at(&root, false).unwrap();
                fs::read(installed(&root)).unwrap()
            };
            assert_eq!(launch(), b"personal");
            fs::rename(system.join("skills"), system.join("away")).unwrap();
            assert_eq!(launch(), CONTENT.as_bytes());
            fs::rename(system.join("away"), system.join("skills")).unwrap();
            assert_eq!(launch(), b"personal");
        }
    }

    #[test]
    fn a_link_that_leads_nowhere_is_not_taken_for_a_personal_skill() {
        for name in ["skills", "skills/cagents"] {
            let directory = crate::test_fixture::tempdir().unwrap();
            let root = directory.path().join("root");
            let link = root.join(name);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(directory.path().join("nowhere"), &link).unwrap();
            // Any error but `AlreadyExists` is logged as a warning.
            assert_eq!(
                install_at(&root, false).unwrap_err().kind(),
                io::ErrorKind::NotFound,
                "{name}"
            );
            assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        }
    }

    #[test]
    fn a_linked_configuration_folder_gets_no_links_to_the_readers_skills() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let elsewhere = directory.path().join("elsewhere");
        let root = directory.path().join("config");
        let system = directory.path().join("system");
        fs::create_dir(&elsewhere).unwrap();
        fs::create_dir_all(system.join("skills/solve")).unwrap();
        install_at(&elsewhere, false).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &root).unwrap();
        share_managed_skills(&root, &system).unwrap();
        assert!(installed(&elsewhere).is_file());
        assert!(!elsewhere.join("skills/solve").exists());
    }

    #[test]
    fn a_skills_folder_the_reader_links_to_an_account_is_left_there() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let root = directory.path().join("account");
        let system = directory.path().join("system");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&system).unwrap();
        install_at(&root, false).unwrap();
        std::os::unix::fs::symlink(root.join("skills"), system.join("skills")).unwrap();
        share_managed_skills(&root, &system).unwrap();
        assert_eq!(fs::read(installed(&root)).unwrap(), CONTENT.as_bytes());
    }

    #[test]
    fn a_linked_antigravity_home_keeps_its_dead_skill_link() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let homes = crate::account::home::Homes::at(directory.path().join("accounts"));
        let system = directory.path().join(".gemini");
        let (key, home) = homes.create(Provider::Antigravity, None).unwrap();
        let elsewhere = directory.path().join("elsewhere");
        fs::rename(&home, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &home).unwrap();
        fs::create_dir(elsewhere.join("config")).unwrap();
        let link = elsewhere.join("config/skills");
        let source = system.join("config/skills");
        std::os::unix::fs::symlink(&source, &link).unwrap();

        share_with_account(&homes, Provider::Antigravity, key, &system);
        assert_eq!(fs::read_link(link).unwrap(), source);
    }

    #[test]
    fn a_launch_gives_an_older_antigravity_account_the_readers_own_files() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let homes = crate::account::home::Homes::at(directory.path().join("accounts"));
        let system = directory.path().join(".gemini");
        let (key, home) = homes.create(Provider::Antigravity, None).unwrap();
        fs::create_dir(home.join("config")).unwrap();
        install_at(&home.join("config"), false).unwrap();
        let personal = system.join("config/skills/solve/SKILL.md");
        fs::create_dir_all(personal.parent().unwrap()).unwrap();
        fs::write(&personal, b"solve").unwrap();
        fs::write(system.join("GEMINI.md"), b"be brief").unwrap();

        let arguments = [
            "acp".to_owned(),
            "--gemini_dir".to_owned(),
            home.to_str().unwrap().to_owned(),
        ];
        let selected = selected_accounts(
            &homes,
            Some(Provider::Antigravity),
            &arguments,
            &BTreeMap::new(),
            directory.path(),
        );
        assert_eq!(selected, [(Provider::Antigravity, key)]);
        for _ in 0..2 {
            share_with_account(&homes, Provider::Antigravity, key, &system);
            assert_eq!(fs::read(home.join("GEMINI.md")).unwrap(), b"be brief");
            assert_eq!(
                fs::read(home.join("config/skills/solve/SKILL.md")).unwrap(),
                b"solve"
            );
        }
        // The bundle goes where the reader's own skills are, as for Claude.
        install_at(&home.join("config"), false).unwrap();
        assert!(installed(&system.join("config")).is_file());
    }

    #[test]
    fn managed_skills_resolve_relative_system_paths() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let ascents = cwd.ancestors().skip(1).count();
        // A shallow account would let the relative input's '..' components
        // clamp at '/', hiding an incorrect resolution against the account.
        let root = (0..ascents).fold(directory.path().join("account"), |root, _| {
            root.join("nested")
        });
        let system = directory.path().join("system");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(system.join("skills")).unwrap();
        // Keep the production call relative to the unchanged process cwd while
        // placing every fixture file outside the account home.
        let relative_system = (0..ascents)
            .map(|_| "..")
            .collect::<std::path::PathBuf>()
            .join(system.strip_prefix("/").unwrap());
        assert!(relative_system.is_relative());
        assert_eq!(
            relative_system.canonicalize().unwrap(),
            system.canonicalize().unwrap()
        );
        assert_eq!(
            root.join(&relative_system)
                .canonicalize()
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound,
            "resolving relative to the account must not reach the system fixture"
        );
        share_managed_skills(&root, &relative_system).unwrap();
        assert!(fs::read_link(root.join("skills")).unwrap().is_absolute());
        assert_eq!(
            root.join("skills").canonicalize().unwrap(),
            system.join("skills").canonicalize().unwrap()
        );
    }

    #[test]
    fn managed_skill_sharing_preserves_current_edits_resources_and_existing_links() {
        for case in [
            "edited",
            "resources",
            "hard-link",
            "skill-link",
            "skills-link",
            "dangling-link",
        ] {
            let directory = crate::test_fixture::tempdir().unwrap();
            let root = directory.path().join("account");
            let system = directory.path().join("system");
            fs::create_dir(&root).unwrap();
            fs::create_dir_all(system.join("skills")).unwrap();
            let path = installed(&root);
            let outside = directory.path().join("outside");
            if case == "skills-link" || case == "dangling-link" {
                if case == "skills-link" {
                    fs::create_dir(&outside).unwrap();
                }
                std::os::unix::fs::symlink(&outside, root.join("skills")).unwrap();
            } else {
                install_at(&root, false).unwrap();
                match case {
                    "edited" => fs::write(&path, b"account edit").unwrap(),
                    "resources" => {
                        fs::write(path.parent().unwrap().join("notes.md"), b"keep").unwrap()
                    }
                    "hard-link" => fs::hard_link(&path, &outside).unwrap(),
                    "skill-link" => {
                        fs::rename(&path, &outside).unwrap();
                        std::os::unix::fs::symlink(&outside, &path).unwrap();
                    }
                    _ => unreachable!(),
                }
            }
            share_managed_skills(&root, &system).unwrap();
            if case == "skills-link" || case == "dangling-link" {
                assert_eq!(fs::read_link(root.join("skills")).unwrap(), outside);
            } else {
                assert!(
                    fs::symlink_metadata(root.join("skills")).unwrap().is_dir(),
                    "{case}"
                );
                let expected = if case == "edited" {
                    b"account edit".as_slice()
                } else {
                    CONTENT.as_bytes()
                };
                assert_eq!(fs::read(&path).unwrap(), expected, "{case}");
            }
        }
    }

    #[test]
    fn managed_skill_sharing_preserves_account_customizations_and_removed_homes() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let system = directory.path().join("system");
        fs::create_dir_all(system.join("skills")).unwrap();
        let root = directory.path().join("removed");
        share_managed_skills(&root, &system).unwrap();
        assert!(!root.exists());
        fs::create_dir_all(root.join("skills/custom")).unwrap();
        fs::write(
            root.join("skills/custom/SKILL.md"),
            b"personal account skill",
        )
        .unwrap();
        share_managed_skills(&root, &system).unwrap();
        assert!(fs::symlink_metadata(root.join("skills")).unwrap().is_dir());
        assert_eq!(
            fs::read(root.join("skills/custom/SKILL.md")).unwrap(),
            b"personal account skill"
        );
    }

    #[test]
    fn legacy_bundle_is_retired_and_current_bundle_is_installed() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let path = legacy(directory.path());
        install_at(directory.path(), false).unwrap();
        assert!(!path.parent().unwrap().exists());
        assert_eq!(
            fs::read(installed(directory.path())).unwrap(),
            CONTENT.as_bytes()
        );
        install_at(directory.path(), false).unwrap();
    }

    #[test]
    fn personal_current_skill_is_preserved_while_legacy_bundle_is_retired() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let path = legacy(directory.path());
        let current = installed(directory.path());
        fs::create_dir_all(current.parent().unwrap()).unwrap();
        fs::write(&current, b"personal skill").unwrap();
        install_at(directory.path(), false).unwrap();
        assert!(!path.parent().unwrap().exists());
        assert_eq!(fs::read(&current).unwrap(), b"personal skill");
    }

    #[test]
    fn legacy_edits_links_and_extra_resources_are_preserved() {
        for case in [
            "edited",
            "file-link",
            "directory-link",
            "hard-link",
            "resources",
            "fifo",
        ] {
            let directory = crate::test_fixture::tempdir().unwrap();
            let path = legacy(directory.path());
            let outside = directory.path().join("outside");
            match case {
                "edited" => fs::write(&path, b"personal legacy skill").unwrap(),
                "file-link" => {
                    fs::rename(&path, &outside).unwrap();
                    std::os::unix::fs::symlink(&outside, &path).unwrap();
                }
                "directory-link" => {
                    fs::rename(path.parent().unwrap(), &outside).unwrap();
                    std::os::unix::fs::symlink(&outside, path.parent().unwrap()).unwrap();
                }
                "hard-link" => fs::hard_link(&path, &outside).unwrap(),
                "resources" => fs::write(path.parent().unwrap().join("notes.md"), b"keep").unwrap(),
                "fifo" => {
                    use std::os::unix::ffi::OsStrExt;
                    fs::remove_file(&path).unwrap();
                    let fifo = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
                    // SAFETY: fifo is a valid NUL-terminated path.
                    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
                }
                _ => unreachable!(),
            }
            install_at(directory.path(), false).unwrap();
            assert!(fs::symlink_metadata(&path).is_ok(), "{case}");
            if case != "fifo" {
                let expected = if case == "edited" {
                    b"personal legacy skill".as_slice()
                } else {
                    LEGACY
                };
                assert_eq!(fs::read(&path).unwrap(), expected, "{case}");
            }
        }
    }

    const OLD: &[u8] = b"earlier bundled revision";
    const NEW: &[u8] = b"current bundled revision";

    fn installed(root: &Path) -> std::path::PathBuf {
        root.join("skills").join(NAME).join("SKILL.md")
    }

    fn assert_preserved(root: &Path, previous: &[&str]) {
        assert_eq!(
            install_bundle(root, false, NEW, previous)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn unedited_earlier_bundle_is_upgraded_in_place() {
        let directory = crate::test_fixture::tempdir().unwrap();
        install_bundle(directory.path(), false, OLD, &[]).unwrap();
        let path = installed(directory.path());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let old = sha256(OLD);
        install_bundle(directory.path(), false, NEW, &[old.as_str()]).unwrap();
        assert_eq!(fs::read(&path).unwrap(), NEW);
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o640);
        assert_eq!(
            fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1,
            "no temporary file is left beside the skill"
        );
        // An identical install is a no-op rather than another replacement.
        install_bundle(directory.path(), false, NEW, &[old.as_str()]).unwrap();
    }

    #[test]
    fn content_outside_the_allowlist_is_preserved() {
        let directory = crate::test_fixture::tempdir().unwrap();
        install_bundle(directory.path(), false, OLD, &[]).unwrap();
        let path = installed(directory.path());
        let mut edited = OLD.to_vec();
        edited.extend_from_slice(b"\nmy own note");
        fs::write(&path, &edited).unwrap();
        assert_preserved(directory.path(), &[sha256(OLD).as_str()]);
        assert_eq!(fs::read(&path).unwrap(), edited);
    }

    #[test]
    fn linked_skill_file_is_never_replaced() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir(&root).unwrap();
        let managed = directory.path().join("dotfiles-SKILL.md");
        fs::write(&managed, OLD).unwrap();
        fs::create_dir_all(root.join("skills").join(NAME)).unwrap();
        let path = installed(&root);
        std::os::unix::fs::symlink(&managed, &path).unwrap();
        assert_preserved(&root, &[sha256(OLD).as_str()]);
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&managed).unwrap(), OLD);
    }

    #[test]
    fn linked_skill_directory_is_never_written() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let root = directory.path().join("root");
        let managed = directory.path().join("dotfiles").join(NAME);
        fs::create_dir_all(&managed).unwrap();
        fs::write(managed.join("SKILL.md"), OLD).unwrap();
        fs::create_dir_all(root.join("skills")).unwrap();
        std::os::unix::fs::symlink(&managed, root.join("skills").join(NAME)).unwrap();
        assert_preserved(&root, &[sha256(OLD).as_str()]);
        assert_eq!(fs::read(managed.join("SKILL.md")).unwrap(), OLD);
        assert_eq!(fs::read_dir(&managed).unwrap().count(), 1);
    }

    #[test]
    fn earlier_bundle_under_linked_root_and_skills_directory_is_upgraded() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let dotfiles = directory.path().join("dotfiles");
        fs::create_dir_all(dotfiles.join("claude")).unwrap();
        fs::create_dir_all(dotfiles.join("skills").join(NAME)).unwrap();
        let skill = dotfiles.join("skills").join(NAME).join("SKILL.md");
        fs::write(&skill, OLD).unwrap();
        // ~/.claude -> dotfiles/claude and ~/.claude/skills -> ../skills.
        let root = directory.path().join(".claude");
        std::os::unix::fs::symlink(dotfiles.join("claude"), &root).unwrap();
        std::os::unix::fs::symlink("../skills", dotfiles.join("claude/skills")).unwrap();
        install_bundle(&root, false, NEW, &[sha256(OLD).as_str()]).unwrap();
        assert_eq!(fs::read(&skill).unwrap(), NEW);
        assert!(fs::symlink_metadata(&skill).unwrap().is_file());
        assert!(
            fs::symlink_metadata(root.join("skills"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // The allowlist still guards linked trees: an edited copy is kept.
        fs::write(&skill, b"edited").unwrap();
        assert_preserved(&root, &[sha256(OLD).as_str()]);
        assert_eq!(fs::read(&skill).unwrap(), b"edited");
    }

    #[test]
    fn hard_linked_skill_file_is_never_replaced() {
        let directory = crate::test_fixture::tempdir().unwrap();
        install_bundle(directory.path(), false, OLD, &[]).unwrap();
        let path = installed(directory.path());
        let managed = directory.path().join("managed-SKILL.md");
        fs::hard_link(&path, &managed).unwrap();
        assert_preserved(directory.path(), &[sha256(OLD).as_str()]);
        assert_eq!(fs::read(&path).unwrap(), OLD);
        assert_eq!(
            fs::metadata(&path).unwrap().ino(),
            fs::metadata(&managed).unwrap().ino()
        );
    }

    #[test]
    fn non_regular_skill_file_is_preserved_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        let directory = crate::test_fixture::tempdir().unwrap();
        install_bundle(directory.path(), false, OLD, &[]).unwrap();
        let path = installed(directory.path());
        fs::remove_file(&path).unwrap();
        let fifo = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is a valid NUL-terminated path for this call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_preserved(directory.path(), &[sha256(OLD).as_str()]);
        assert!(!fs::symlink_metadata(&path).unwrap().is_file());
    }
}
