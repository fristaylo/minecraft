use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};
use tauri::{AppHandle, State};

use crate::api::{self, CmdError, Kind, Manifest, ManifestFile, Policy, Role, Side, BASE};
use crate::download::{Ctx, Task};
use crate::launch::{self, Auth, Instance};
use crate::{account, AppState};

const STATE_FILE: &str = ".sync.json";
const COMPAT_PACK: &str = "vanillabackport:freshly_animated_legacy";

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct SyncState {
    version: Option<String>,
    files: HashMap<String, Installed>,
    optional: HashMap<String, bool>,
    known_packs: HashSet<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Installed {
    sha1: String,
    policy: Policy,
}

struct Plan<'a> {
    downloads: Vec<&'a ManifestFile>,
    remove: Vec<PathBuf>,
    files: HashMap<String, Installed>,
}

#[derive(Serialize)]
pub struct LocalPackState {
    installed_version: Option<String>,
    version: String,
    update_bytes: u64,
    optional: HashMap<String, bool>,
}

#[tauri::command]
pub async fn play(
    app: AppHandle,
    state: State<'_, AppState>,
    pack_id: String,
) -> Result<(), CmdError> {
    let (access_token, me) = account::signed_in(&app, &state).await?;
    if me.role == Role::Pending {
        return Err(anyhow!("Your account is awaiting administrator approval").into());
    }
    let manifest = api::manifest(&state.client, &access_token, &pack_id).await?;
    let packs = sync(&Ctx::new(&app, &state), &manifest).await?;
    launch::launch(
        app,
        state,
        Instance {
            id: manifest.id,
            minecraft: manifest.minecraft,
            loader: manifest.loader,
            java_major: manifest.java,
            server: manifest.server,
            packs,
        },
        Auth {
            name: me.name,
            uuid: me.id,
            access_token,
        },
    )
    .await
    .map_err(anyhow::Error::msg)?;
    Ok(())
}

#[tauri::command]
pub async fn set_optional(
    state: State<'_, AppState>,
    pack_id: String,
    path: String,
    enabled: bool,
) -> Result<(), CmdError> {
    let dir = instance_dir(&state, &pack_id);
    let mut sync_state = load(&dir).await;
    sync_state.optional.insert(path, enabled);
    Ok(save(&dir, &sync_state).await?)
}

#[tauri::command]
pub async fn local_pack_state(
    app: AppHandle,
    state: State<'_, AppState>,
    pack_id: String,
) -> Result<LocalPackState, CmdError> {
    let (token, _) = account::signed_in(&app, &state).await?;
    let manifest = api::manifest(&state.client, &token, &pack_id).await?;
    let dir = instance_dir(&state, &pack_id);
    let sync_state = load(&dir).await;
    let plan = plan(&dir, &manifest, &sync_state).await?;
    Ok(LocalPackState {
        installed_version: sync_state.version,
        version: manifest.version.clone(),
        update_bytes: plan.downloads.iter().map(|f| f.size).sum(),
        optional: sync_state.optional,
    })
}

#[tauri::command]
pub async fn reset_configs(
    app: AppHandle,
    state: State<'_, AppState>,
    pack_id: String,
) -> Result<(), CmdError> {
    let (token, _) = account::signed_in(&app, &state).await?;
    let manifest = api::manifest(&state.client, &token, &pack_id).await?;
    let dir = instance_dir(&state, &pack_id);
    let mut sync_state = load(&dir).await;
    for file in manifest
        .files
        .iter()
        .filter(|f| f.policy == Policy::Once && f.side != Side::Server)
    {
        match tokio::fs::remove_file(resolve(&dir, &file.path)?).await {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(anyhow::Error::from(e).into()),
            _ => {}
        }
        sync_state.files.remove(&file.path);
    }
    Ok(save(&dir, &sync_state).await?)
}

async fn sync(ctx: &Ctx, manifest: &Manifest) -> Result<Vec<String>> {
    let dir = ctx.root.join("instances").join(&manifest.id);
    let mut sync_state = load(&dir).await;
    let plan = plan(&dir, manifest, &sync_state).await?;
    for path in &plan.remove {
        match tokio::fs::remove_file(path).await {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    let tasks = plan
        .downloads
        .iter()
        .map(|file| {
            Ok(Task {
                url: if file.url.starts_with('/') {
                    format!("{BASE}{}", file.url)
                } else {
                    file.url.clone()
                },
                path: resolve(&dir, &file.path)?,
                sha1: Some(file.sha1.clone()),
                size: file.size,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    ctx.download("sync", &manifest.name, tasks).await?;
    sync_state.version = Some(manifest.version.clone());
    sync_state.files = plan.files;
    save(&dir, &sync_state).await?;
    Ok(managed_packs(manifest, &sync_state))
}

async fn plan<'a>(dir: &Path, manifest: &'a Manifest, state: &SyncState) -> Result<Plan<'a>> {
    let mut plan = Plan {
        downloads: Vec::new(),
        remove: Vec::new(),
        files: HashMap::new(),
    };
    for file in manifest.files.iter().filter(|f| f.side != Side::Server) {
        let target = resolve(dir, &file.path)?;
        let last = state.files.get(&file.path);
        if !is_enabled(file, state) {
            if last.is_some() {
                plan.remove.push(target);
            }
            continue;
        }
        let installed = Installed {
            sha1: file.sha1.clone(),
            policy: file.policy,
        };
        match file.policy {
            Policy::Managed => {
                let valid = if last.is_some_and(|l| l.sha1 == file.sha1) {
                    target.exists()
                } else {
                    let disk = file_sha1(&target).await;
                    let valid = disk.as_deref() == Some(file.sha1.as_str());
                    if disk.is_some() && !valid {
                        plan.remove.push(target);
                    }
                    valid
                };
                if !valid {
                    plan.downloads.push(file);
                }
                plan.files.insert(file.path.clone(), installed);
            }
            Policy::Once => {
                let disk = file_sha1(&target).await;
                let write = match (&disk, last) {
                    (None, _) => true,
                    (Some(disk), Some(last)) => *disk == last.sha1 && last.sha1 != file.sha1,
                    (Some(_), None) => false,
                };
                if write {
                    if disk.is_some() {
                        plan.remove.push(target);
                    }
                    plan.downloads.push(file);
                    plan.files.insert(file.path.clone(), installed);
                } else if let Some(last) = last {
                    plan.files.insert(file.path.clone(), last.clone());
                }
            }
        }
    }
    let listed: HashSet<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
    for (path, installed) in &state.files {
        if installed.policy == Policy::Managed && !listed.contains(path.as_str()) {
            plan.remove.push(resolve(dir, path)?);
        }
    }
    Ok(plan)
}

pub async fn write_options(
    dir: &Path,
    fullscreen: bool,
    packs: &[String],
    client_jar: &Path,
) -> Result<()> {
    let mut state = load(dir).await;
    let managed: Vec<String> = packs.iter().map(|p| pack_id(p)).collect();
    let mut owned: HashSet<String> = state.known_packs.iter().map(|p| pack_id(p)).collect();
    owned.extend(managed.iter().cloned());
    let incompatible = incompatible_packs(
        client_jar.to_owned(),
        packs.iter().map(|p| (pack_id(p), dir.join(p))).collect(),
    )
    .await?;
    let options = dir.join("options.txt");
    let existing = match tokio::fs::read_to_string(&options).await {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let mut lines: Vec<String> = existing.lines().map(str::to_owned).collect();
    set_line(&mut lines, "fullscreen", fullscreen.to_string());
    edit_list(&mut lines, "resourcePacks", &["vanilla"], |list| {
        list.retain(|p| !owned.contains(p) && p != COMPAT_PACK);
        let mut ordered = managed.clone();
        if let Some(fresh) = ordered.iter().position(|id| id.contains("FreshAnimations")) {
            ordered.insert(fresh + 1, COMPAT_PACK.to_owned());
        }
        list.extend(ordered);
    })?;
    edit_list(&mut lines, "incompatibleResourcePacks", &[], |list| {
        list.retain(|p| !owned.contains(p));
        list.extend(incompatible);
    })?;
    let output = lines.join("\n") + "\n";
    if output != existing {
        tokio::fs::write(&options, output).await?;
    }
    state.known_packs = packs.iter().cloned().collect();
    save(dir, &state).await
}

fn instance_dir(state: &AppState, pack_id: &str) -> PathBuf {
    state
        .settings
        .lock()
        .unwrap()
        .game_dir
        .join("instances")
        .join(pack_id)
}

fn resolve(dir: &Path, path: &str) -> Result<PathBuf> {
    if !Path::new(path)
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
    {
        bail!("invalid file path {path}");
    }
    Ok(dir.join(path))
}

async fn load(dir: &Path) -> SyncState {
    tokio::fs::read(dir.join(STATE_FILE))
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

async fn save(dir: &Path, state: &SyncState) -> Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    tokio::fs::write(dir.join(STATE_FILE), serde_json::to_vec_pretty(state)?).await?;
    Ok(())
}

async fn file_sha1(path: &Path) -> Option<String> {
    let bytes = tokio::fs::read(path).await.ok()?;
    Some(format!("{:x}", Sha1::digest(&bytes)))
}

fn is_enabled(file: &ManifestFile, state: &SyncState) -> bool {
    !file.optional
        || state
            .optional
            .get(&file.path)
            .copied()
            .unwrap_or(file.default_enabled)
}

fn pack_id(path: &str) -> String {
    format!("file/{}", path.strip_prefix("resourcepacks/").unwrap_or(path))
}

fn managed_packs(manifest: &Manifest, state: &SyncState) -> Vec<String> {
    manifest
        .files
        .iter()
        .filter(|f| f.kind == Kind::Resourcepack && f.side != Side::Server && is_enabled(f, state))
        .map(|f| f.path.clone())
        .collect()
}

fn set_line(lines: &mut Vec<String>, key: &str, value: String) {
    let prefix = format!("{key}:");
    let line = format!("{prefix}{value}");
    match lines.iter_mut().find(|l| l.starts_with(&prefix)) {
        Some(existing) => *existing = line,
        None => lines.push(line),
    }
}

fn edit_list(
    lines: &mut Vec<String>,
    key: &str,
    default: &[&str],
    edit: impl FnOnce(&mut Vec<String>),
) -> Result<()> {
    let prefix = format!("{key}:");
    let fallback = || default.iter().map(|s| (*s).to_owned()).collect();
    let mut list: Vec<String> = match lines.iter().find_map(|l| l.strip_prefix(&prefix)) {
        Some(raw) => serde_json::from_str(raw).unwrap_or_else(|e| {
            eprintln!("options.txt: cannot parse {key} ({e}), rebuilding it");
            fallback()
        }),
        None => fallback(),
    };
    edit(&mut list);
    set_line(lines, key, serde_json::to_string(&list)?);
    Ok(())
}

async fn incompatible_packs(
    client_jar: PathBuf,
    packs: Vec<(String, PathBuf)>,
) -> Result<Vec<String>> {
    tokio::task::spawn_blocking(move || {
        let jar = File::open(&client_jar)
            .with_context(|| format!("client jar {}", client_jar.display()))?;
        let game = match game_format(jar) {
            Ok(game) => game,
            Err(e) => {
                eprintln!("cannot read game resource format ({e:#}), treating packs as compatible");
                return Ok(Vec::new());
            }
        };
        Ok(packs
            .into_iter()
            .filter(|(id, path)| match pack_range(path) {
                Ok((min, max)) => game < min || game > max,
                Err(e) => {
                    eprintln!("cannot read pack.mcmeta of {id} ({e:#}), treating it as compatible");
                    false
                }
            })
            .map(|(id, _)| id)
            .collect())
    })
    .await?
}

fn game_format(jar: File) -> Result<u64> {
    zip_json(jar, "version.json")?
        .pointer("/pack_version/resource")
        .and_then(Value::as_u64)
        .context("no pack_version.resource")
}

fn pack_range(path: &Path) -> Result<(u64, u64)> {
    let meta = zip_json(File::open(path)?, "pack.mcmeta")?;
    let pack = meta.get("pack").context("no pack section")?;
    let bound = |v: Option<&Value>| v.and_then(Value::as_f64).map(|n| n as u64);
    match pack.get("supported_formats") {
        Some(Value::Array(a)) => bound(a.first()).zip(bound(a.get(1))),
        Some(Value::Object(o)) => bound(o.get("min_inclusive")).zip(bound(o.get("max_inclusive"))),
        Some(single) => single.as_u64().map(|n| (n, n)),
        None => bound(pack.get("pack_format")).map(|n| (n, n)),
    }
    .context("no valid supported format")
}

fn zip_json(file: File, name: &str) -> Result<Value> {
    Ok(serde_json::from_reader(zip::ZipArchive::new(file)?.by_name(name)?)?)
}
