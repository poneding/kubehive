use crate::{
    models::*,
    registry::ClusterRegistry,
    remote_command::{command_succeeded, status_failure},
    remote_output::read_limited,
};
use k8s_openapi::api::core::v1::Pod;
use kube::{
    api::{Api, AttachParams},
    Client,
};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};
use tauri::ipc::Channel;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_BATCH_PATHS: usize = 1_000;
/// Per-file upload ceiling. Uploads stream from the local file while the exec
/// stdin stream is open, so this only guards against a mistyped selection; it
/// is not a memory constraint.
pub const MAX_UPLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Read buffer used while streaming a local file into the exec stdin stream.
const UPLOAD_CHUNK_BYTES: usize = 128 * 1024;
/// Progress is reported at most once per this many bytes.
const UPLOAD_PROGRESS_BYTES: u64 = 4 * 1024 * 1024;
/// Local upload sources remembered per session; enough for several picker and
/// drop rounds without letting the list grow for the whole process lifetime.
const MAX_REMEMBERED_SOURCES: usize = 256;
/// How long the paths of an OS drop stay resolvable before the user has to drop
/// the files again.
const DROP_TTL: Duration = Duration::from_secs(300);
/// Reported when a cancel request wins over the transfer.
const UPLOAD_CANCELLED: &str = "Upload cancelled before it completed";
const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;

/// Streams stdin into a `.part` file beside the destination and renames it into
/// place only once the byte count matches, so a dropped connection, a container
/// restart or a disk error can never leave a truncated file at a real path.
///
/// `$1` is the destination, `$2` the expected byte count and `$3` is `1` when an
/// existing destination may be replaced.
const UPLOAD_SCRIPT: &str = r#"set -eu
dest=$1
expected=$2
# Follow a symlinked destination so the upload keeps writing through the link
# instead of replacing it with a regular file.
if [ -L "$dest" ]; then
  resolved=$(readlink -f "$dest" 2>/dev/null || true)
  [ -z "$resolved" ] || dest=$resolved
fi
[ ! -d "$dest" ] || { echo 'Path is a directory' >&2; exit 20; }
if [ "$3" != "1" ]; then
  [ ! -e "$dest" ] && [ ! -L "$dest" ] || { echo 'Destination already exists' >&2; exit 20; }
fi
dir=${dest%/*}
[ -n "$dir" ] || dir=/
tmp="$dir/.kubehive-upload-$$.part"
trap 'rm -f "$tmp"' EXIT INT TERM HUP
cat > "$tmp"
actual=$(wc -c < "$tmp" | tr -d ' ')
[ "$actual" -eq "$expected" ] || { echo "Upload incomplete: received $actual of $expected bytes" >&2; exit 22; }
mode=
[ ! -e "$dest" ] || mode=$(stat -c %a "$dest" 2>/dev/null || stat -f %Lp "$dest" 2>/dev/null || true)
[ -z "$mode" ] || chmod "$mode" "$tmp"
mv -f "$tmp" "$dest"
"#;

/// Local files the user picked for upload in this session. The webview can name
/// any path, so [`upload`] only accepts files that the native dialog or a drop
/// resolved first. Entries are canonical paths, so a symlink cannot be swapped
/// for a different file between the picker and the upload.
#[derive(Default)]
pub struct UploadSources {
    state: Mutex<UploadState>,
}

#[derive(Default)]
struct UploadState {
    allowed: VecDeque<PathBuf>,
    /// Paths from the most recent OS drop, so the webview cannot resolve a drop
    /// it invented.
    dropped: VecDeque<(Instant, PathBuf)>,
}

impl UploadSources {
    /// Remembers a resolved source, moving a repeated entry back to the front.
    pub fn allow(&self, path: PathBuf) {
        let mut state = self.lock();
        state.allowed.retain(|candidate| candidate != &path);
        state.allowed.push_front(path);
        while state.allowed.len() > MAX_REMEMBERED_SOURCES {
            state.allowed.pop_back();
        }
    }

    pub fn is_allowed(&self, path: &Path) -> bool {
        self.lock()
            .allowed
            .iter()
            .any(|candidate| candidate.as_path() == path)
    }

    /// Releases a source after a completed upload. A failed attempt keeps its
    /// entry so the "destination already exists" retry still passes.
    pub fn release(&self, path: &Path) {
        self.lock()
            .allowed
            .retain(|candidate| candidate.as_path() != path);
    }

    /// Records the paths of the OS drop that just happened; it replaces any
    /// previous one so only the latest drop can be resolved.
    pub fn record_drop(&self, paths: &[PathBuf]) {
        let now = Instant::now();
        let mut state = self.lock();
        state.dropped.clear();
        state
            .dropped
            .extend(paths.iter().cloned().map(|path| (now, path)));
    }

    /// True when every requested path came from the most recent drop. The drop
    /// is single use, so a stale payload cannot be replayed.
    pub fn take_drop(&self, paths: &[PathBuf]) -> bool {
        if paths.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut state = self.lock();
        state
            .dropped
            .retain(|(recorded, _)| now.duration_since(*recorded) <= DROP_TTL);
        let resolved = !state.dropped.is_empty()
            && paths
                .iter()
                .all(|path| state.dropped.iter().any(|(_, dropped)| dropped == path));
        if resolved {
            state.dropped.clear();
        }
        resolved
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, UploadState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Cancellation handles for in-flight uploads, keyed by the id the UI sends, so
/// a cancel can be requested while the streaming command is still running.
#[derive(Default)]
pub struct UploadCancels {
    tokens: Mutex<HashMap<String, CancellationToken>>,
}

impl UploadCancels {
    /// Registers the upload. An empty id is not registered, so such an upload
    /// simply cannot be cancelled.
    fn register(&self, id: &str) -> CancellationToken {
        let token = CancellationToken::new();
        if !id.is_empty() {
            self.lock().insert(id.to_string(), token.clone());
        }
        token
    }

    /// Cancels a running upload; `false` when the id is unknown or finished.
    pub fn cancel(&self, id: &str) -> bool {
        let token = self.lock().get(id).cloned();
        match token {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    fn finish(&self, id: &str) {
        if !id.is_empty() {
            self.lock().remove(id);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, CancellationToken>> {
        self.tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

const DELETE_PATHS_SCRIPT: &str = r#"
set -u
requested=$#
deleted=0
failed=0
for path do
  if [ ! -e "$path" ] && [ ! -L "$path" ]; then
    printf 'Path does not exist: %s\n' "$path" >&2
    failed=$((failed + 1))
    continue
  fi

  detail=
  if detail=$(rm -rf "$path" 2>&1); then
    if [ ! -e "$path" ] && [ ! -L "$path" ]; then
      deleted=$((deleted + 1))
    else
      printf 'Path remains after deletion: %s. It may be a mounted path or its parent directory may be read-only.\n' "$path" >&2
      failed=$((failed + 1))
    fi
  else
    if [ -n "$detail" ]; then
      printf 'Unable to delete %s: %s\n' "$path" "$detail" >&2
    else
      printf 'Unable to delete %s: rm exited unsuccessfully.\n' "$path" >&2
    fi
    failed=$((failed + 1))
  fi
done

if [ "$failed" -ne 0 ]; then
  printf 'Deleted %s of %s selected path(s); %s failed.\n' "$deleted" "$requested" "$failed" >&2
  exit 22
fi
"#;

pub async fn directory_context(
    registry: &ClusterRegistry,
    target: ContainerFileTarget,
) -> Result<ContainerDirectoryContext, String> {
    let script = r#"
set -eu
work_dir=$(pwd -P 2>/dev/null || pwd)
home_dir=${HOME:-}
if [ -z "$home_dir" ] || [ ! -d "$home_dir" ]; then
  home_dir=$(cd ~ 2>/dev/null && pwd -P || true)
fi
if [ -z "$home_dir" ] || [ ! -d "$home_dir" ]; then
  home_dir=$work_dir
fi
printf '%s\n%s\n' "$work_dir" "$home_dir"
"#;
    let output = exec_shell(registry, &target, script, &[], None).await?;
    let text = String::from_utf8(output.stdout)
        .map_err(|_| "The container returned invalid directory context".to_string())?;
    let mut lines = text.lines();
    let work_dir = normalize_container_path(lines.next().unwrap_or("/"))?;
    let home_dir = normalize_container_path(lines.next().unwrap_or(&work_dir))?;
    Ok(ContainerDirectoryContext { work_dir, home_dir })
}

pub async fn list(
    registry: &ClusterRegistry,
    request: ContainerPathRequest,
) -> Result<Vec<ContainerFileEntry>, String> {
    let path = normalize_container_path(&request.path)?;
    let script = r#"
set -eu
dir=$1
[ -d "$dir" ] || { echo "Not a directory: $dir" >&2; exit 20; }
for item in "$dir"/* "$dir"/.[!.]* "$dir"/..?*; do
  [ -e "$item" ] || [ -L "$item" ] || continue
  name=${item##*/}
  if [ -L "$item" ]; then kind=symlink
  elif [ -d "$item" ]; then kind=directory
  else kind=file
  fi
  values=$(stat -c '%s %Y %a' "$item" 2>/dev/null || stat -f '%z %m %Lp' "$item" 2>/dev/null || printf '0 0 0')
  set -- $values
  readable=0; writable=0
  [ -r "$item" ] && readable=1
  [ -w "$item" ] && writable=1
  encoded=$(printf '%s' "$name" | od -An -tx1 | tr -d ' \n')
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$kind" "${1:-0}" "${2:-0}" "${3:-0}" "$readable" "$writable" "$encoded"
done
"#;
    let output = exec_shell(
        registry,
        &request.target,
        script,
        std::slice::from_ref(&path),
        None,
    )
    .await?;
    parse_listing(&path, &output.stdout)
}

pub async fn read_text(
    registry: &ClusterRegistry,
    request: ContainerPathRequest,
) -> Result<ContainerTextFile, String> {
    let path = normalize_container_path(&request.path)?;
    let script = format!(
        "set -eu\n[ -f \"$1\" ] || {{ echo 'Not a regular file' >&2; exit 20; }}\nsize=$(wc -c < \"$1\")\n[ \"$size\" -le {MAX_TEXT_BYTES} ] || {{ echo 'File is larger than the {MAX_TEXT_BYTES} byte text editor limit' >&2; exit 21; }}\ncat \"$1\""
    );
    let output = exec_shell(
        registry,
        &request.target,
        &script,
        std::slice::from_ref(&path),
        None,
    )
    .await?;
    let content = String::from_utf8(output.stdout)
        .map_err(|_| "The selected file is not valid UTF-8 text".to_string())?;
    Ok(ContainerTextFile { path, content })
}

pub async fn write_text(
    registry: &ClusterRegistry,
    request: ContainerWriteTextRequest,
) -> Result<(), String> {
    if request.content.len() > MAX_TEXT_BYTES {
        return Err(format!("Text files are limited to {MAX_TEXT_BYTES} bytes"));
    }
    let path = normalize_container_path(&request.path)?;
    reject_root_mutation(&path)?;
    let script =
        "set -eu\n[ ! -d \"$1\" ] || { echo 'Path is a directory' >&2; exit 20; }\ncat > \"$1\"";
    exec_shell(
        registry,
        &request.target,
        script,
        &[path],
        Some(request.content.into_bytes()),
    )
    .await?;
    Ok(())
}

pub async fn upload(
    registry: &ClusterRegistry,
    sources: &UploadSources,
    cancels: &UploadCancels,
    request: ContainerUploadRequest,
    on_progress: Channel<ContainerUploadProgress>,
) -> Result<(), String> {
    let source = canonical_upload_source(&request.source_path).await?;
    if !sources.is_allowed(&source) {
        return Err(format!(
            "{} was not selected for upload in this session",
            source.display()
        ));
    }
    let size = validate_upload_source(&source, MAX_UPLOAD_BYTES).await?;
    let path = normalize_container_path(&request.path)?;
    reject_root_mutation(&path)?;
    let file = tokio::fs::File::open(&source)
        .await
        .map_err(|error| format!("Unable to read {}: {error}", source.display()))?;
    let token = cancels.register(&request.upload_id);
    let args = [
        path,
        size.to_string(),
        if request.overwrite { "1" } else { "0" }.to_string(),
    ];
    // Cancelling drops the exec stream. That is safe because the container
    // script only renames the `.part` file once every expected byte arrived.
    let outcome = tokio::select! {
        biased;
        () = token.cancelled() => Err(UPLOAD_CANCELLED.to_string()),
        result = exec_shell_stream(
            registry,
            &request.target,
            UPLOAD_SCRIPT,
            &args,
            file,
            size,
            on_progress,
        ) => result,
    };
    cancels.finish(&request.upload_id);
    outcome?;
    sources.release(&source);
    Ok(())
}

/// Resolves a client-supplied path to the file it really names, before the
/// allowlist or the size limit is consulted.
async fn canonical_upload_source(path: &str) -> Result<PathBuf, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("No local file was selected for upload".into());
    }
    tokio::fs::canonicalize(trimmed)
        .await
        .map_err(|error| format!("Unable to read {trimmed}: {error}"))
}

/// Checks a local upload source before the container stream is opened, so a
/// wrong selection fails without touching the cluster. Returns the size that
/// progress reporting will use as the total.
async fn validate_upload_source(source: &Path, limit: u64) -> Result<u64, String> {
    let metadata = tokio::fs::metadata(source)
        .await
        .map_err(|error| format!("Unable to read {}: {error}", source.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "{} is not a regular file and cannot be uploaded",
            source.display()
        ));
    }
    if metadata.len() > limit {
        return Err(format!(
            "{} is larger than the {} per-file upload limit",
            source.display(),
            format_bytes(limit)
        ));
    }
    Ok(metadata.len())
}

pub async fn create_directory(
    registry: &ClusterRegistry,
    request: ContainerPathRequest,
) -> Result<(), String> {
    let path = normalize_container_path(&request.path)?;
    reject_root_mutation(&path)?;
    exec_shell(
        registry,
        &request.target,
        "set -eu\n[ ! -e \"$1\" ] && [ ! -L \"$1\" ] || { echo 'Path already exists' >&2; exit 20; }\nmkdir \"$1\"",
        &[path],
        None,
    )
    .await?;
    Ok(())
}

pub async fn create_file(
    registry: &ClusterRegistry,
    request: ContainerPathRequest,
) -> Result<(), String> {
    let path = normalize_container_path(&request.path)?;
    reject_root_mutation(&path)?;
    exec_shell(
        registry,
        &request.target,
        "set -eu\n[ ! -e \"$1\" ] && [ ! -L \"$1\" ] || { echo 'Path already exists' >&2; exit 20; }\n: > \"$1\"",
        &[path],
        None,
    )
    .await?;
    Ok(())
}

pub async fn rename(
    registry: &ClusterRegistry,
    request: ContainerRenameRequest,
) -> Result<(), String> {
    let source = normalize_container_path(&request.path)?;
    reject_root_mutation(&source)?;
    let name = validate_file_name(&request.new_name)?;
    let parent = parent_path(&source);
    let destination = join_container_path(&parent, &name)?;
    transfer(
        registry,
        &request.target,
        &source,
        &destination,
        TransferOperation::Move,
    )
    .await
}

pub async fn move_path(
    registry: &ClusterRegistry,
    request: ContainerTransferRequest,
) -> Result<(), String> {
    let source = normalize_container_path(&request.source_path)?;
    let destination = normalize_container_path(&request.destination_path)?;
    reject_root_mutation(&source)?;
    reject_root_mutation(&destination)?;
    transfer(
        registry,
        &request.target,
        &source,
        &destination,
        TransferOperation::Move,
    )
    .await
}

pub async fn copy_path(
    registry: &ClusterRegistry,
    request: ContainerTransferRequest,
) -> Result<(), String> {
    let source = normalize_container_path(&request.source_path)?;
    let destination = normalize_container_path(&request.destination_path)?;
    reject_root_mutation(&source)?;
    reject_root_mutation(&destination)?;
    transfer(
        registry,
        &request.target,
        &source,
        &destination,
        TransferOperation::Copy,
    )
    .await
}

pub async fn delete_path(
    registry: &ClusterRegistry,
    request: ContainerPathRequest,
) -> Result<(), String> {
    delete_paths(
        registry,
        ContainerBatchPathRequest {
            target: request.target,
            paths: vec![request.path],
        },
    )
    .await
}

pub async fn delete_paths(
    registry: &ClusterRegistry,
    request: ContainerBatchPathRequest,
) -> Result<(), String> {
    let paths = normalize_delete_paths(&request.paths)?;
    exec_shell(registry, &request.target, DELETE_PATHS_SCRIPT, &paths, None).await?;
    Ok(())
}

pub async fn download(
    registry: &ClusterRegistry,
    destination: &Path,
    request: ContainerDownloadRequest,
) -> Result<String, String> {
    let path = normalize_container_path(&request.path)?;
    reject_root_mutation(&path)?;
    let directory = destination
        .parent()
        .ok_or_else(|| "The download destination has no parent directory".to_string())?;
    tokio::fs::create_dir_all(directory)
        .await
        .map_err(|error| format!("Unable to create the download directory: {error}"))?;
    let source_name = base_name(&path);
    let partial = download_partial_path(directory);
    let result = if request.directory {
        let parent = parent_path(&path);
        exec_shell_to_file(
            registry,
            &request.target,
            "set -eu\n[ -d \"$1/$2\" ] || { echo 'Not a directory' >&2; exit 20; }\ntar -czf - -C \"$1\" \"$2\"",
            &[parent, source_name],
            &partial,
        )
        .await
    } else {
        exec_shell_to_file(
            registry,
            &request.target,
            "set -eu\n[ -f \"$1\" ] || { echo 'Not a regular file' >&2; exit 20; }\ncat \"$1\"",
            &[path],
            &partial,
        )
        .await
    };
    if let Err(error) = result {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(error);
    }
    finalize_download(&partial, destination).await?;
    Ok(destination.to_string_lossy().into_owned())
}

pub async fn download_batch(
    registry: &ClusterRegistry,
    destination: &Path,
    request: ContainerBatchDownloadRequest,
) -> Result<String, String> {
    let paths = normalize_batch_paths(&request.paths)?;
    let directory = destination
        .parent()
        .ok_or_else(|| "The download destination has no parent directory".to_string())?;
    tokio::fs::create_dir_all(directory)
        .await
        .map_err(|error| format!("Unable to create the download directory: {error}"))?;
    let partial = download_partial_path(directory);
    let script = r#"
set -eu
stage=${TMPDIR:-/tmp}/kubehive-files-$$
mkdir "$stage"
trap 'rm -rf "$stage"' EXIT HUP INT TERM
shift
for source do
  [ -e "$source" ] || [ -L "$source" ] || { echo "Path does not exist: $source" >&2; exit 20; }
  name=${source##*/}
  target=$stage/$name
  suffix=2
  while [ -e "$target" ] || [ -L "$target" ]; do
    target=$stage/$name-$suffix
    suffix=$((suffix + 1))
  done
  cp -a "$source" "$target"
done
tar -czf - -C "$stage" .
"#;
    let mut args = vec!["--".to_string()];
    args.extend(paths);
    let result = exec_shell_to_file(registry, &request.target, script, &args, &partial).await;
    if let Err(error) = result {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(error);
    }
    finalize_download(&partial, destination).await?;
    Ok(destination.to_string_lossy().into_owned())
}

fn normalize_delete_paths(values: &[String]) -> Result<Vec<String>, String> {
    let mut paths = normalize_batch_paths(values)?;
    paths.sort_by_key(String::len);
    let mut roots = Vec::with_capacity(paths.len());
    for path in paths {
        if !roots
            .iter()
            .any(|root: &String| path.starts_with(&format!("{root}/")))
        {
            roots.push(path);
        }
    }
    Ok(roots)
}

fn normalize_batch_paths(values: &[String]) -> Result<Vec<String>, String> {
    if values.is_empty() {
        return Err("Select at least one container path".into());
    }
    if values.len() > MAX_BATCH_PATHS {
        return Err(format!(
            "Batch operations are limited to {MAX_BATCH_PATHS} paths"
        ));
    }
    let mut paths = Vec::with_capacity(values.len());
    for value in values {
        let path = normalize_container_path(value)?;
        reject_root_mutation(&path)?;
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

enum TransferOperation {
    Move,
    Copy,
}

async fn transfer(
    registry: &ClusterRegistry,
    target: &ContainerFileTarget,
    source: &str,
    destination: &str,
    operation: TransferOperation,
) -> Result<(), String> {
    validate_transfer_paths(source, destination)?;
    let command = match operation {
        TransferOperation::Move => "mv",
        TransferOperation::Copy => "cp -a",
    };
    let script = format!(
        "set -eu\n[ -e \"$1\" ] || [ -L \"$1\" ] || {{ echo 'Source does not exist' >&2; exit 20; }}\n[ ! -e \"$2\" ] && [ ! -L \"$2\" ] || {{ echo 'Destination already exists' >&2; exit 21; }}\n{command} \"$1\" \"$2\""
    );
    exec_shell(
        registry,
        target,
        &script,
        &[source.to_string(), destination.to_string()],
        None,
    )
    .await?;
    Ok(())
}

fn validate_transfer_paths(source: &str, destination: &str) -> Result<(), String> {
    if source == destination {
        return Err("Source and destination are the same".into());
    }
    if destination.starts_with(&format!("{source}/")) {
        return Err("A path cannot be moved or copied inside itself".into());
    }
    Ok(())
}

struct CommandOutput {
    stdout: Vec<u8>,
}

/// Stdin payload for a container command. Uploads stream straight from the
/// local file so the whole file never has to be buffered in memory.
enum Stdin {
    Bytes(Vec<u8>),
    File {
        file: tokio::fs::File,
        total: u64,
        progress: Channel<ContainerUploadProgress>,
    },
}

async fn exec_shell(
    registry: &ClusterRegistry,
    target: &ContainerFileTarget,
    script: &str,
    args: &[String],
    input: Option<Vec<u8>>,
) -> Result<CommandOutput, String> {
    exec_shell_with(registry, target, script, args, input.map(Stdin::Bytes)).await
}

async fn exec_shell_stream(
    registry: &ClusterRegistry,
    target: &ContainerFileTarget,
    script: &str,
    args: &[String],
    file: tokio::fs::File,
    total: u64,
    progress: Channel<ContainerUploadProgress>,
) -> Result<CommandOutput, String> {
    exec_shell_with(
        registry,
        target,
        script,
        args,
        Some(Stdin::File {
            file,
            total,
            progress,
        }),
    )
    .await
}

async fn exec_shell_with(
    registry: &ClusterRegistry,
    target: &ContainerFileTarget,
    script: &str,
    args: &[String],
    stdin: Option<Stdin>,
) -> Result<CommandOutput, String> {
    validate_target(target)?;
    let has_stdin = stdin.is_some();
    let client = registry.streaming_client(&target.cluster_id).await?;
    let command = shell_command(script, args, target.host_root);
    let mut params = AttachParams {
        container: target
            .container
            .clone()
            .filter(|value| !value.trim().is_empty()),
        stdin: has_stdin,
        stdout: true,
        stderr: true,
        tty: false,
        ..Default::default()
    };
    params.max_stdin_buf_size = Some(64 * 1024);
    params.max_stdout_buf_size = Some(64 * 1024);
    let pods: Api<Pod> = Api::namespaced(client, target.namespace.trim());
    let mut process = pods
        .exec(target.pod.trim(), command, &params)
        .await
        .map_err(|error| format!("Unable to access container files: {error}"))?;
    let status = process.take_status();
    let mut stdout_reader = process
        .stdout()
        .ok_or_else(|| "The container file stream did not provide stdout".to_string())?;
    let mut stderr_reader = process
        .stderr()
        .ok_or_else(|| "The container file stream did not provide stderr".to_string())?;
    let mut stdin_writer = if has_stdin {
        Some(
            process
                .stdin()
                .ok_or_else(|| "The container file stream did not provide stdin".to_string())?,
        )
    } else {
        None
    };
    let write = async move {
        let mut write_error = None;
        if let (Some(mut writer), Some(stdin)) = (stdin_writer.take(), stdin) {
            let written = match stdin {
                Stdin::Bytes(data) => writer
                    .write_all(&data)
                    .await
                    .map_err(|error| format!("Unable to upload file data: {error}")),
                Stdin::File {
                    mut file,
                    total,
                    progress,
                } => stream_file(&mut writer, &mut file, total, &progress).await,
            };
            if let Err(error) = written {
                write_error = Some(error);
            }
            // A rejected upload (an existing destination, for example) breaks
            // stdin; the container's own message is reported instead.
            if let Err(error) = writer.shutdown().await {
                write_error
                    .get_or_insert_with(|| format!("Unable to finish the upload stream: {error}"));
            }
        }
        Ok::<Option<String>, String>(write_error)
    };
    let (write_failure, stdout, stderr_bytes) = tokio::try_join!(
        write,
        read_limited(&mut stdout_reader, "container command output"),
        read_limited(&mut stderr_reader, "container command errors"),
    )?;
    let join_result = process.join().await;
    let status = match status {
        Some(status) => status.await,
        None => None,
    };
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
    let status_error = status_failure(status.as_ref());
    if let Err(error) = join_result {
        return Err(remote_error(
            error.to_string(),
            &stderr,
            status_error.as_deref(),
        ));
    }
    if !command_succeeded(status.as_ref(), &stderr) {
        return Err(remote_error(
            "Container command failed".into(),
            &stderr,
            status_error.as_deref(),
        ));
    }
    // The container accepted the command, so a stdin failure is the real cause.
    if let Some(failure) = write_failure {
        return Err(failure);
    }
    Ok(CommandOutput { stdout })
}

/// Streams a local file into the exec stdin stream, reporting progress as it
/// goes. The buffer stays small no matter how large the file is.
async fn stream_file<W>(
    writer: &mut W,
    file: &mut tokio::fs::File,
    total: u64,
    progress: &Channel<ContainerUploadProgress>,
) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0_u8; UPLOAD_CHUNK_BYTES];
    let mut sent = 0_u64;
    let mut reported = 0_u64;
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|error| format!("Unable to read the upload source: {error}"))?;
        if read == 0 {
            break;
        }
        writer
            .write_all(&buffer[..read])
            .await
            .map_err(|error| format!("Unable to upload file data: {error}"))?;
        sent += read as u64;
        if sent - reported >= UPLOAD_PROGRESS_BYTES || sent >= total {
            reported = sent;
            // A closed window drops the receiver; the transfer must continue.
            let _ = progress.send(ContainerUploadProgress { sent, total });
        }
    }
    Ok(())
}

async fn exec_shell_to_file(
    registry: &ClusterRegistry,
    target: &ContainerFileTarget,
    script: &str,
    args: &[String],
    destination: &Path,
) -> Result<(), String> {
    validate_target(target)?;
    let client: Client = registry.streaming_client(&target.cluster_id).await?;
    let pods: Api<Pod> = Api::namespaced(client, target.namespace.trim());
    let params = AttachParams {
        container: target
            .container
            .clone()
            .filter(|value| !value.trim().is_empty()),
        stdin: false,
        stdout: true,
        stderr: true,
        tty: false,
        ..Default::default()
    };
    let mut process = pods
        .exec(
            target.pod.trim(),
            shell_command(script, args, target.host_root),
            &params,
        )
        .await
        .map_err(|error| format!("Unable to start the container download: {error}"))?;
    let status = process.take_status();
    let mut stdout = process
        .stdout()
        .ok_or_else(|| "The container download did not provide stdout".to_string())?;
    let mut stderr = process
        .stderr()
        .ok_or_else(|| "The container download did not provide stderr".to_string())?;
    let mut file = tokio::fs::File::create(destination)
        .await
        .map_err(|error| format!("Unable to create the download file: {error}"))?;
    let copy = async {
        tokio::io::copy(&mut stdout, &mut file)
            .await
            .map_err(|error| format!("Unable to save the container download: {error}"))?;
        file.flush()
            .await
            .map_err(|error| format!("Unable to flush the download file: {error}"))
    };
    let (_, stderr_bytes) =
        tokio::try_join!(copy, read_limited(&mut stderr, "container download errors"),)?;
    let join_result = process.join().await;
    let status = match status {
        Some(status) => status.await,
        None => None,
    };
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
    let status_error = status_failure(status.as_ref());
    if let Err(error) = join_result {
        return Err(remote_error(
            error.to_string(),
            &stderr,
            status_error.as_deref(),
        ));
    }
    if !command_succeeded(status.as_ref(), &stderr) {
        return Err(remote_error(
            "Container download failed".into(),
            &stderr,
            status_error.as_deref(),
        ));
    }
    Ok(())
}

/// Builds `sh -c <script> kubehive <args>`. Node host sessions (`host_root`)
/// enter the host filesystem first via `chroot /host`, so every path argument
/// and tool resolution applies to the Node host instead of the helper Pod.
fn shell_command(script: &str, args: &[String], host_root: bool) -> Vec<String> {
    let mut command = Vec::with_capacity(args.len() + 4);
    if host_root {
        command.extend(
            ["chroot", "/host", "sh", "-c"]
                .into_iter()
                .map(String::from),
        );
    } else {
        command.push("sh".into());
        command.push("-c".into());
    }
    command.push(script.to_string());
    command.push("kubehive".to_string());
    command.extend(args.iter().cloned());
    command
}

fn validate_target(target: &ContainerFileTarget) -> Result<(), String> {
    if target.cluster_id.trim().is_empty() {
        return Err("A cluster is required".into());
    }
    if target.namespace.trim().is_empty() {
        return Err("A namespace is required".into());
    }
    if target.pod.trim().is_empty() {
        return Err("A Pod is required".into());
    }
    Ok(())
}

fn remote_error(fallback: String, stderr: &str, status: Option<&str>) -> String {
    if !stderr.is_empty() {
        stderr.to_string()
    } else if let Some(status) = status.filter(|value| !value.is_empty()) {
        status.to_string()
    } else {
        fallback
    }
}

fn parse_listing(directory: &str, bytes: &[u8]) -> Result<Vec<ContainerFileEntry>, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "The container returned an invalid directory listing".to_string())?;
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let fields = line.split('\t').collect::<Vec<_>>();
            if fields.len() != 7 {
                return Err("The container returned a malformed directory listing".to_string());
            }
            let kind = match fields[0] {
                "file" | "directory" | "symlink" => fields[0].to_string(),
                _ => return Err("The container returned an unknown file type".to_string()),
            };
            let name_bytes = decode_hex(fields[6])?;
            let name = String::from_utf8(name_bytes)
                .map_err(|_| "A container file name is not valid UTF-8".to_string())?;
            let path = join_container_path(directory, &name)?;
            Ok(ContainerFileEntry {
                name,
                path,
                kind,
                size: fields[1].parse().unwrap_or(0),
                modified_at: fields[2].parse().unwrap_or(0),
                permissions: fields[3].to_string(),
                readable: fields[4] == "1",
                writable: fields[5] == "1",
            })
        })
        .collect()
}

fn decode_hex(value: &str) -> Result<Vec<u8>, String> {
    if !value.len().is_multiple_of(2) || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("The container returned an invalid file name".into());
    }
    (0..value.len())
        .step_by(2)
        .map(|index| {
            u8::from_str_radix(&value[index..index + 2], 16).map_err(|error| error.to_string())
        })
        .collect()
}

pub(crate) fn normalize_container_path(value: &str) -> Result<String, String> {
    if value.is_empty() || !value.starts_with('/') {
        return Err("Container paths must be absolute".into());
    }
    if value.contains('\0') {
        return Err("Container paths cannot contain NUL bytes".into());
    }
    let mut parts = Vec::new();
    for part in value.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err("Container path escapes the filesystem root".into());
                }
            }
            value => parts.push(value),
        }
    }
    Ok(if parts.is_empty() {
        "/".into()
    } else {
        format!("/{}", parts.join("/"))
    })
}

fn validate_file_name(value: &str) -> Result<String, String> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\0')
    {
        return Err("Enter a valid file name without path separators".into());
    }
    Ok(value.to_string())
}

fn join_container_path(parent: &str, name: &str) -> Result<String, String> {
    let name = validate_file_name(name)?;
    normalize_container_path(&format!("{}/{}", parent.trim_end_matches('/'), name))
}

fn parent_path(path: &str) -> String {
    Path::new(path)
        .parent()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("/")
        .to_string()
}

/// Renders a byte count for user-facing limit messages.
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value >= 10.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn base_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("container-files")
        .to_string()
}

fn reject_root_mutation(path: &str) -> Result<(), String> {
    if path == "/" {
        Err("The container filesystem root cannot be changed".into())
    } else {
        Ok(())
    }
}

fn safe_local_component(value: &str) -> String {
    let value: String = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let value = value.trim_matches(['-', '.']);
    if value.is_empty() {
        "container-files".into()
    } else {
        value.chars().take(100).collect()
    }
}

/// Local file name shown in the native save dialog before the user picks a
/// folder. The container path is validated here so an invalid path fails
/// before the dialog opens.
pub fn suggested_download_name(path: &str, directory: bool) -> Result<String, String> {
    let path = normalize_container_path(path)?;
    reject_root_mutation(&path)?;
    Ok(download_file_name(&base_name(&path), directory))
}

fn download_file_name(source: &str, directory: bool) -> String {
    let source = safe_local_component(source);
    if directory {
        format!("{source}.tar.gz")
    } else {
        source
    }
}

fn download_partial_path(downloads: &Path) -> PathBuf {
    downloads.join(format!(".kubehive-download-{}.part", Uuid::new_v4()))
}

async fn finalize_download(partial: &Path, destination: &Path) -> Result<(), String> {
    if tokio::fs::try_exists(destination)
        .await
        .map_err(|error| format!("Unable to finish the download: {error}"))?
    {
        tokio::fs::remove_file(destination)
            .await
            .map_err(|error| format!("Unable to replace the existing download: {error}"))?;
    }
    tokio::fs::rename(partial, destination)
        .await
        .map_err(|error| format!("Unable to finish the download: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    /// The upload script always runs against container (POSIX) paths. On
    /// Windows the harness hands it drive-letter paths with forward slashes so
    /// MSYS `sh` can still act on them.
    fn script_path(path: &Path) -> String {
        let text = path.to_string_lossy();
        if cfg!(windows) {
            text.replace('\\', "/")
        } else {
            text.to_string()
        }
    }

    /// Runs the upload script the way the container does: the payload arrives on
    /// stdin, everything else is an argument.
    fn run_upload_script(
        destination: &Path,
        expected: u64,
        overwrite: bool,
        data: &[u8],
    ) -> std::process::Output {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(UPLOAD_SCRIPT)
            .arg("kubehive")
            .arg(script_path(destination))
            .arg(expected.to_string())
            .arg(if overwrite { "1" } else { "0" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The script exits before reading stdin when it rejects the destination,
        // so a broken pipe here is expected.
        let _ = child.stdin.as_mut().unwrap().write_all(data);
        drop(child.stdin.take());
        child.wait_with_output().unwrap()
    }

    /// Partial upload files left behind by the script, if any.
    fn partial_uploads(directory: &Path) -> Vec<String> {
        std::fs::read_dir(directory)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".kubehive-upload-"))
            .collect()
    }

    #[test]
    fn normalizes_absolute_container_paths() {
        assert_eq!(
            normalize_container_path("/var//log/./app"),
            Ok("/var/log/app".into())
        );
        assert_eq!(
            normalize_container_path("/var/log/../tmp"),
            Ok("/var/tmp".into())
        );
        assert!(normalize_container_path("relative/file").is_err());
        assert!(normalize_container_path("/../../etc").is_err());
    }

    #[test]
    fn listing_parser_decodes_unusual_names_without_shell_injection() {
        let listing = b"directory\t0\t1710000000\t755\t1\t1\t666f6c6465720a6e616d65\nfile\t42\t1710000001\t644\t1\t0\t61202724286229\nfile\t3\t1710000002\t644\t1\t1\t20666f6f20\n";
        let entries = parse_listing("/tmp", listing).unwrap();
        assert_eq!(entries[0].name, "folder\nname");
        assert_eq!(entries[0].path, "/tmp/folder\nname");
        assert_eq!(entries[1].name, "a '$(b)");
        assert_eq!(entries[1].size, 42);
        assert!(!entries[1].writable);
        assert_eq!(entries[2].name, " foo ");
        assert_eq!(entries[2].path, "/tmp/ foo ");
    }

    #[test]
    fn validates_and_deduplicates_batch_paths() {
        assert!(normalize_batch_paths(&[]).is_err());
        assert!(normalize_batch_paths(&["/".into()]).is_err());
        assert_eq!(
            normalize_batch_paths(&["/app/a".into(), "/app/./a".into(), "/tmp/b".into()]).unwrap(),
            vec!["/app/a", "/tmp/b"]
        );
    }

    #[test]
    fn deletion_paths_deduplicate_nested_selections() {
        assert!(normalize_delete_paths(&[]).is_err());
        assert_eq!(
            normalize_delete_paths(&[
                "/app/logs/old.log".into(),
                "/app".into(),
                "/tmp/cache".into()
            ])
            .unwrap(),
            vec!["/app", "/tmp/cache"]
        );
    }

    #[test]
    fn delete_script_removes_paths_with_shell_metacharacters() {
        let temporary = tempfile::tempdir().unwrap();
        let target = temporary.path().join("quoted '$value file.txt");
        std::fs::write(&target, "delete me").unwrap();

        let output = Command::new("sh")
            .arg("-c")
            .arg(DELETE_PATHS_SCRIPT)
            .arg("kubehive")
            .arg(&target)
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "delete script failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!target.exists());
    }

    #[test]
    fn delete_script_continues_after_a_stale_batch_path() {
        let temporary = tempfile::tempdir().unwrap();
        let existing = temporary.path().join("existing.txt");
        let missing = temporary.path().join("already-gone.txt");
        std::fs::write(&existing, "delete me").unwrap();

        let output = Command::new("sh")
            .arg("-c")
            .arg(DELETE_PATHS_SCRIPT)
            .arg("kubehive")
            .arg(&missing)
            .arg(&existing)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(
            !existing.exists(),
            "valid batch paths should still be deleted"
        );
        assert!(stderr.contains("Path does not exist"));
        assert!(stderr.contains("Deleted 1 of 2 selected path(s); 1 failed."));
    }

    #[test]
    fn rejects_recursive_or_identical_transfers() {
        assert!(validate_transfer_paths("/app", "/app").is_err());
        assert!(validate_transfer_paths("/app", "/app/archive").is_err());
        assert!(validate_transfer_paths("/app", "/application").is_ok());
        assert!(validate_transfer_paths("/app", "/tmp/app").is_ok());
    }

    #[test]
    fn rejects_mutating_the_filesystem_root() {
        assert!(reject_root_mutation("/").is_err());
        assert!(reject_root_mutation("/tmp").is_ok());
    }

    #[test]
    fn download_names_preserve_source_names_without_timestamps() {
        assert_eq!(download_file_name("app.log", false), "app.log");
        assert_eq!(download_file_name("config", false), "config");
        assert_eq!(download_file_name("config", true), "config.tar.gz");
        assert_eq!(
            suggested_download_name("/var/log/app.log", false).unwrap(),
            "app.log"
        );
        assert_eq!(
            suggested_download_name("/workspace/config", true).unwrap(),
            "config.tar.gz"
        );
        assert!(suggested_download_name("/", true).is_err());
    }

    #[tokio::test]
    async fn finalized_download_replaces_an_existing_file_without_renaming() {
        let temporary = tempfile::tempdir().unwrap();
        let destination = temporary.path().join("app.log");
        let partial = temporary.path().join("download.part");
        tokio::fs::write(&destination, "old content").await.unwrap();
        tokio::fs::write(&partial, "new content").await.unwrap();

        finalize_download(&partial, &destination).await.unwrap();

        assert_eq!(destination.file_name().unwrap(), "app.log");
        assert_eq!(
            tokio::fs::read_to_string(&destination).await.unwrap(),
            "new content"
        );
        assert!(!partial.exists());
    }

    #[test]
    fn upload_limits_are_reported_in_readable_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.0 MiB");
        assert_eq!(format_bytes(MAX_UPLOAD_BYTES), "4.0 GiB");
    }

    #[tokio::test]
    async fn upload_sources_must_be_regular_files_within_the_limit() {
        let temporary = tempfile::tempdir().unwrap();
        let file = temporary.path().join("payload.bin");
        tokio::fs::write(&file, "0123456789").await.unwrap();

        assert_eq!(validate_upload_source(&file, 10).await.unwrap(), 10);

        let too_large = validate_upload_source(&file, 9).await.unwrap_err();
        assert!(too_large.contains("9 B per-file upload limit"));

        let directory = validate_upload_source(temporary.path(), MAX_UPLOAD_BYTES)
            .await
            .unwrap_err();
        assert!(directory.contains("is not a regular file"));

        let missing = validate_upload_source(&temporary.path().join("missing"), MAX_UPLOAD_BYTES)
            .await
            .unwrap_err();
        assert!(missing.contains("Unable to read"));
    }

    #[test]
    fn upload_script_replaces_the_destination_and_keeps_its_mode() {
        let temporary = tempfile::tempdir().unwrap();
        let destination = temporary.path().join("app.conf");
        std::fs::write(&destination, "old content").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let output = run_upload_script(&destination, 11, true, b"new content");

        assert!(
            output.status.success(),
            "upload script failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "new content"
        );
        assert!(partial_uploads(temporary.path()).is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&destination)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "the existing mode is preserved");
        }
    }

    #[test]
    fn upload_script_creates_a_new_destination() {
        let temporary = tempfile::tempdir().unwrap();
        let destination = temporary.path().join("nested").join("app.conf");
        std::fs::create_dir(temporary.path().join("nested")).unwrap();

        let output = run_upload_script(&destination, 11, false, b"new content");

        assert!(output.status.success());
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "new content"
        );
        assert!(partial_uploads(temporary.path().join("nested").as_path()).is_empty());
    }

    #[test]
    fn upload_script_keeps_the_existing_file_when_the_stream_is_short() {
        let temporary = tempfile::tempdir().unwrap();
        let destination = temporary.path().join("app.conf");
        std::fs::write(&destination, "old content").unwrap();

        let output = run_upload_script(&destination, 32, true, b"partial");
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(stderr.contains("Upload incomplete: received 7 of 32 bytes"));
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "old content"
        );
        assert!(partial_uploads(temporary.path()).is_empty());
    }

    #[test]
    fn upload_script_refuses_an_existing_destination_without_overwrite() {
        let temporary = tempfile::tempdir().unwrap();
        let destination = temporary.path().join("app.conf");
        std::fs::write(&destination, "old content").unwrap();

        let output = run_upload_script(&destination, 11, false, b"new content");

        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Destination already exists"));
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "old content"
        );
        assert!(partial_uploads(temporary.path()).is_empty());
    }

    #[test]
    fn upload_sources_only_allow_resolved_paths() {
        let sources = UploadSources::default();
        let allowed = PathBuf::from("/data/app.conf");
        let other = PathBuf::from("/etc/shadow");

        sources.allow(allowed.clone());

        assert!(sources.is_allowed(&allowed));
        assert!(!sources.is_allowed(&other));
        sources.release(&allowed);
        assert!(!sources.is_allowed(&allowed));
    }

    #[test]
    fn upload_sources_keep_repeated_paths_alive_longest() {
        let sources = UploadSources::default();
        for index in 0..MAX_REMEMBERED_SOURCES - 1 {
            sources.allow(PathBuf::from(format!("/tmp/{index}.txt")));
        }
        let repeated = PathBuf::from("/tmp/repeated.txt");
        sources.allow(repeated.clone());
        sources.allow(repeated.clone());

        sources.allow(PathBuf::from("/tmp/newest.txt"));

        assert!(
            !sources.is_allowed(&PathBuf::from("/tmp/0.txt")),
            "the oldest entry is dropped"
        );
        assert!(sources.is_allowed(&repeated));
        assert!(sources.is_allowed(&PathBuf::from("/tmp/newest.txt")));
    }

    #[test]
    fn uploaded_paths_resolve_only_when_the_drop_matches() {
        let sources = UploadSources::default();
        let dropped = vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.txt")];
        sources.record_drop(&dropped);

        assert!(
            !sources.take_drop(&[PathBuf::from("/etc/shadow")]),
            "a path that was never dropped is rejected"
        );
        assert!(
            sources.take_drop(&dropped),
            "the recorded drop still resolves after a rejected attempt"
        );
        assert!(!sources.take_drop(&dropped), "a drop is single use");
    }

    #[test]
    fn a_new_drop_replaces_the_previous_one() {
        let sources = UploadSources::default();
        let first = vec![PathBuf::from("/tmp/first.txt")];
        let second = vec![PathBuf::from("/tmp/second.txt")];

        sources.record_drop(&first);
        sources.record_drop(&second);

        assert!(!sources.take_drop(&first));
        assert!(sources.take_drop(&second));
    }

    #[test]
    fn upload_cancels_only_reach_running_uploads() {
        let cancels = UploadCancels::default();
        assert!(!cancels.cancel("upload-1"));

        let token = cancels.register("upload-1");
        assert!(!token.is_cancelled());
        assert!(cancels.cancel("upload-1"));
        assert!(token.is_cancelled());

        cancels.finish("upload-1");
        assert!(!cancels.cancel("upload-1"));
    }

    #[test]
    fn uploads_without_an_id_cannot_be_cancelled() {
        let cancels = UploadCancels::default();
        let token = cancels.register("");

        assert!(!cancels.cancel(""));
        assert!(!token.is_cancelled());
    }
}
