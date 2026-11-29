use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;

use super::{
    storage::{self, CheckpointStorage},
    Checkpoint, CheckpointMetadata, CheckpointPaths, CheckpointResult, CheckpointStrategy,
    FileSnapshot, FileState, FileTracker, SessionTimeline,
};

/// Manages checkpoint operations for a session
/// What a restore will do, worked out before anything changes.
pub struct RestorePlan {
    pub checkpoint: crate::checkpoint::Checkpoint,
    pub checkpoint_id: String,
    pub messages: String,
    pub project_root: PathBuf,
    pub target: std::collections::HashMap<PathBuf, FileSnapshot>,
    pub deletes: Vec<PathBuf>,
    pub writes: Vec<PathBuf>,
    pub skipped: Vec<String>,
}

impl RestorePlan {
    /// Text for the confirmation dialog.
    pub fn describe(&self) -> String {
        let list = |v: &Vec<PathBuf>| {
            let mut out = String::new();
            for p in v.iter().take(25) {
                out.push_str(&format!("  • {}\n", p.display()));
            }
            if v.len() > 25 {
                out.push_str(&format!("  … and {} more\n", v.len() - 25));
            }
            out
        };
        let mut t = format!(
            "Project: {}\nThe conversation is also rewound to this checkpoint.\n\n",
            self.project_root.display()
        );
        if self.deletes.is_empty() && self.writes.is_empty() {
            t.push_str("No files need to change.\n");
        }
        if !self.deletes.is_empty() {
            t.push_str(&format!("DELETE {} file(s):\n{}\n", self.deletes.len(), list(&self.deletes)));
        }
        if !self.writes.is_empty() {
            t.push_str(&format!("Overwrite or create {} file(s):\n{}", self.writes.len(), list(&self.writes)));
        }
        t
    }
}

pub struct CheckpointManager {
    project_id: String,
    session_id: String,
    project_path: PathBuf,
    file_tracker: Arc<RwLock<FileTracker>>,
    pub storage: Arc<CheckpointStorage>,
    timeline: Arc<RwLock<SessionTimeline>>,
    current_messages: Arc<RwLock<Vec<String>>>, // JSONL messages
}

impl CheckpointManager {
    pub fn project_path(&self) -> &std::path::Path {
        &self.project_path
    }

    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    /// Create a new checkpoint manager
    pub async fn new(
        project_id: String,
        session_id: String,
        project_path: PathBuf,
        claude_dir: PathBuf,
    ) -> Result<Self> {
        let storage = Arc::new(CheckpointStorage::new(claude_dir.clone()));

        // Initialize storage
        storage.init_storage(&project_id, &session_id)?;

        // Load or create timeline
        let paths = CheckpointPaths::new(&claude_dir, &project_id, &session_id);
        let timeline = if paths.timeline_file.exists() {
            storage.load_timeline(&paths.timeline_file)?
        } else {
            SessionTimeline::new(session_id.clone())
        };

        let file_tracker = FileTracker {
            tracked_files: HashMap::new(),
        };

        Ok(Self {
            project_id,
            session_id,
            project_path,
            file_tracker: Arc::new(RwLock::new(file_tracker)),
            storage,
            timeline: Arc::new(RwLock::new(timeline)),
            current_messages: Arc::new(RwLock::new(Vec::new())),
        })
    }

    /// Track a new message in the session
    pub async fn track_message(&self, jsonl_message: String) -> Result<()> {
        let mut messages = self.current_messages.write().await;
        messages.push(jsonl_message.clone());

        // Parse message to check for tool usage
        if let Ok(msg) = serde_json::from_str::<serde_json::Value>(&jsonl_message) {
            if let Some(content) = msg.get("message").and_then(|m| m.get("content")) {
                if let Some(content_array) = content.as_array() {
                    for item in content_array {
                        if item.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
                            if let Some(tool_name) = item.get("name").and_then(|n| n.as_str()) {
                                if let Some(input) = item.get("input") {
                                    self.track_tool_operation(tool_name, input).await?;
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Track file operations from tool usage
    async fn track_tool_operation(&self, tool: &str, input: &serde_json::Value) -> Result<()> {
        match tool.to_lowercase().as_str() {
            "edit" | "write" | "multiedit" => {
                if let Some(file_path) = input.get("file_path").and_then(|p| p.as_str()) {
                    self.track_file_modification(file_path).await?;
                }
            }
            "bash" => {
                // Try to detect file modifications from bash commands
                if let Some(command) = input.get("command").and_then(|c| c.as_str()) {
                    self.track_bash_side_effects(command).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Track a file modification
    pub async fn track_file_modification(&self, file_path: &str) -> Result<()> {
        // RatKnight fork: Claude's tools report absolute paths. Track them
        // relative to the project, and ignore anything outside it.
        let rel = match self.safe_rel(std::path::Path::new(file_path)) {
            Ok(rel) => rel,
            Err(_) => return Ok(()),
        };
        let file_path = rel.to_string_lossy().into_owned();
        let file_path = file_path.as_str();
        let mut tracker = self.file_tracker.write().await;
        let full_path = self.project_path.join(file_path);

        // Read current file state
        let (hash, exists, _size, modified) = if full_path.is_file() {
            let content = fs::read(&full_path).unwrap_or_default();
            let metadata = fs::metadata(&full_path)?;
            let modified = metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| {
                    Utc.timestamp_opt(d.as_secs() as i64, d.subsec_nanos())
                        .unwrap()
                })
                .unwrap_or_else(Utc::now);

            (
                storage::CheckpointStorage::calculate_file_hash(&content),
                true,
                metadata.len(),
                modified,
            )
        } else {
            (String::new(), false, 0, Utc::now())
        };

        // Check if file has actually changed
        let is_modified =
            if let Some(existing_state) = tracker.tracked_files.get(&PathBuf::from(file_path)) {
                // File is modified if:
                // 1. Hash has changed
                // 2. Existence state has changed
                // 3. It was already marked as modified
                existing_state.last_hash != hash
                    || existing_state.exists != exists
                    || existing_state.is_modified
            } else {
                // New file is always considered modified
                true
            };

        tracker.tracked_files.insert(
            PathBuf::from(file_path),
            FileState {
                last_hash: hash,
                is_modified,
                last_modified: modified,
                exists,
            },
        );

        Ok(())
    }

    /// Track potential file changes from bash commands
    async fn track_bash_side_effects(&self, command: &str) -> Result<()> {
        // Common file-modifying commands
        let file_commands = [
            "echo", "cat", "cp", "mv", "rm", "touch", "sed", "awk", "npm", "yarn", "pnpm", "bun",
            "cargo", "make", "gcc", "g++",
        ];

        // Simple heuristic: if command contains file-modifying operations
        for cmd in &file_commands {
            if command.contains(cmd) {
                // Mark all tracked files as potentially modified
                let mut tracker = self.file_tracker.write().await;
                for (_, state) in tracker.tracked_files.iter_mut() {
                    state.is_modified = true;
                }
                break;
            }
        }

        Ok(())
    }

    /// Create a checkpoint
    pub async fn create_checkpoint(
        &self,
        description: Option<String>,
        parent_checkpoint_id: Option<String>,
    ) -> Result<CheckpointResult> {
        let messages = self.current_messages.read().await;
        let message_index = messages.len().saturating_sub(1);

        // Extract metadata from the last user message
        let (user_prompt, model_used, total_tokens) =
            self.extract_checkpoint_metadata(&messages).await?;

        // Ensure every file in the project is tracked so new checkpoints include all files
        // Recursively walk the project directory and track each file
        fn collect_files(
            dir: &std::path::Path,
            base: &std::path::Path,
            files: &mut Vec<std::path::PathBuf>,
        ) -> Result<(), std::io::Error> {
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                let file_type = entry.file_type()?;
                if file_type.is_symlink() {
                    // Never follow links out of the project.
                    continue;
                }
                if file_type.is_dir() {
                    // Skip hidden directories like .git, and build/dependency output
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        if name.starts_with('.')
                            || matches!(name, "node_modules" | "target" | "__pycache__")
                        {
                            continue;
                        }
                    }
                    collect_files(&path, base, files)?;
                } else if file_type.is_file() {
                    // Compute relative path from project root
                    if let Ok(rel) = path.strip_prefix(base) {
                        files.push(rel.to_path_buf());
                    }
                }
            }
            Ok(())
        }
        let mut all_files = Vec::new();
        let project_dir = &self.project_path;
        let _ = collect_files(project_dir.as_path(), project_dir.as_path(), &mut all_files);
        for rel in all_files {
            if let Some(p) = rel.to_str() {
                // Track each file for snapshot
                let _ = self.track_file_modification(p).await;
            }
        }

        // Generate checkpoint ID early so snapshots reference it
        let checkpoint_id = storage::CheckpointStorage::generate_checkpoint_id();

        // Create file snapshots
        let file_snapshots = self.create_file_snapshots(&checkpoint_id).await?;

        // Generate checkpoint struct
        let checkpoint = Checkpoint {
            id: checkpoint_id.clone(),
            session_id: self.session_id.clone(),
            project_id: self.project_id.clone(),
            message_index,
            timestamp: Utc::now(),
            description,
            parent_checkpoint_id: {
                if let Some(parent_id) = parent_checkpoint_id {
                    Some(parent_id)
                } else {
                    // Perform an asynchronous read to avoid blocking within the runtime
                    let timeline = self.timeline.read().await;
                    timeline.current_checkpoint_id.clone()
                }
            },
            metadata: CheckpointMetadata {
                total_tokens,
                model_used,
                user_prompt,
                file_changes: file_snapshots.len(),
                snapshot_size: storage::CheckpointStorage::estimate_checkpoint_size(
                    &messages.join("\n"),
                    &file_snapshots,
                ),
            },
        };

        // Save checkpoint
        let messages_content = messages.join("\n");
        let result = self.storage.save_checkpoint(
            &self.project_id,
            &self.session_id,
            &checkpoint,
            file_snapshots,
            &messages_content,
        )?;

        // Reload timeline from disk so in-memory timeline has updated nodes and total_checkpoints
        let claude_dir = self.storage.claude_dir.clone();
        let paths = CheckpointPaths::new(&claude_dir, &self.project_id, &self.session_id);
        let updated_timeline = self.storage.load_timeline(&paths.timeline_file)?;
        {
            let mut timeline_lock = self.timeline.write().await;
            *timeline_lock = updated_timeline;
        }

        // Update timeline (current checkpoint only)
        let mut timeline = self.timeline.write().await;
        timeline.current_checkpoint_id = Some(checkpoint_id);

        // Reset file tracker
        let mut tracker = self.file_tracker.write().await;
        for (_, state) in tracker.tracked_files.iter_mut() {
            state.is_modified = false;
        }

        Ok(result)
    }

    /// Extract metadata from messages for checkpoint
    async fn extract_checkpoint_metadata(
        &self,
        messages: &[String],
    ) -> Result<(String, String, u64)> {
        let mut user_prompt = String::new();
        let mut model_used = String::from("unknown");
        let mut total_tokens = 0u64;

        // Iterate through messages in reverse to find the last user prompt
        for msg_str in messages.iter().rev() {
            if let Ok(msg) = serde_json::from_str::<serde_json::Value>(msg_str) {
                // Check for user message
                if msg.get("type").and_then(|t| t.as_str()) == Some("user") {
                    if let Some(content) = msg
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .and_then(|c| c.as_array())
                    {
                        for item in content {
                            if item.get("type").and_then(|t| t.as_str()) == Some("text") {
                                if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                                    user_prompt = text.to_string();
                                    break;
                                }
                            }
                        }
                    }
                }

                // Extract model info
                if let Some(model) = msg.get("model").and_then(|m| m.as_str()) {
                    model_used = model.to_string();
                }

                // Also check for model in message.model (assistant messages)
                if let Some(message) = msg.get("message") {
                    if let Some(model) = message.get("model").and_then(|m| m.as_str()) {
                        model_used = model.to_string();
                    }
                }

                // Count tokens - check both top-level and nested usage
                // First check for usage in message.usage (assistant messages)
                if let Some(message) = msg.get("message") {
                    if let Some(usage) = message.get("usage") {
                        if let Some(input) = usage.get("input_tokens").and_then(|t| t.as_u64()) {
                            total_tokens += input;
                        }
                        if let Some(output) = usage.get("output_tokens").and_then(|t| t.as_u64()) {
                            total_tokens += output;
                        }
                        // Also count cache tokens
                        if let Some(cache_creation) = usage
                            .get("cache_creation_input_tokens")
                            .and_then(|t| t.as_u64())
                        {
                            total_tokens += cache_creation;
                        }
                        if let Some(cache_read) = usage
                            .get("cache_read_input_tokens")
                            .and_then(|t| t.as_u64())
                        {
                            total_tokens += cache_read;
                        }
                    }
                }

                // Then check for top-level usage (result messages)
                if let Some(usage) = msg.get("usage") {
                    if let Some(input) = usage.get("input_tokens").and_then(|t| t.as_u64()) {
                        total_tokens += input;
                    }
                    if let Some(output) = usage.get("output_tokens").and_then(|t| t.as_u64()) {
                        total_tokens += output;
                    }
                    // Also count cache tokens
                    if let Some(cache_creation) = usage
                        .get("cache_creation_input_tokens")
                        .and_then(|t| t.as_u64())
                    {
                        total_tokens += cache_creation;
                    }
                    if let Some(cache_read) = usage
                        .get("cache_read_input_tokens")
                        .and_then(|t| t.as_u64())
                    {
                        total_tokens += cache_read;
                    }
                }
            }
        }

        Ok((user_prompt, model_used, total_tokens))
    }

    /// Create file snapshots for all tracked modified files
    async fn create_file_snapshots(&self, checkpoint_id: &str) -> Result<Vec<FileSnapshot>> {
        let tracker = self.file_tracker.read().await;
        let mut snapshots = Vec::new();

        for (rel_path, state) in &tracker.tracked_files {
            // Skip files that haven't been modified
            if !state.is_modified {
                continue;
            }

            let full_path = self.project_path.join(rel_path);

            let (content, exists, permissions, size, current_hash) = if full_path.is_file() {
                let content = fs::read(&full_path)
                    .with_context(|| format!("Failed to read {}", full_path.display()))?;
                let current_hash = storage::CheckpointStorage::calculate_file_hash(&content);

                // Don't skip based on hash - if is_modified is true, we should snapshot it
                // The hash check in track_file_modification already determined if it changed

                let metadata = fs::metadata(&full_path)?;
                let permissions = {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        Some(metadata.permissions().mode())
                    }
                    #[cfg(not(unix))]
                    {
                        None
                    }
                };
                (content, true, permissions, metadata.len(), current_hash)
            } else {
                (Vec::new(), false, None, 0, String::new())
            };

            snapshots.push(FileSnapshot {
                checkpoint_id: checkpoint_id.to_string(),
                file_path: rel_path.clone(),
                content,
                hash: current_hash,
                is_deleted: !exists,
                permissions,
                size,
            });
        }

        Ok(snapshots)
    }

    /// A project-relative path with only normal components. Absolute paths
    /// inside the project are made relative; anything else is rejected.
    fn safe_rel(&self, path: &std::path::Path) -> Result<PathBuf> {
        use std::path::Component;
        let rel = if path.is_absolute() {
            let canon = crate::security::canonicalize_lenient(path).unwrap_or_else(|_| path.to_path_buf());
            let root = self.project_path.canonicalize().unwrap_or_else(|_| self.project_path.clone());
            canon
                .strip_prefix(&root)
                .or_else(|_| path.strip_prefix(&self.project_path))
                .map_err(|_| anyhow::anyhow!("{} is outside the project", path.display()))?
                .to_path_buf()
        } else {
            path.to_path_buf()
        };
        if rel.as_os_str().is_empty() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
            anyhow::bail!("Unsafe checkpoint path: {}", path.display());
        }
        Ok(rel)
    }

    /// Checkpoint ids from the root down to `target`.
    fn chain_to(node: &crate::checkpoint::TimelineNode, target: &str, out: &mut Vec<String>) -> bool {
        out.push(node.checkpoint.id.clone());
        if node.checkpoint.id == target {
            return true;
        }
        for child in &node.children {
            if Self::chain_to(child, target, out) {
                return true;
            }
        }
        out.pop();
        false
    }

    /// Work out what restoring `checkpoint_id` would change, without changing
    /// anything. All content is loaded and verified here.
    ///
    /// RatKnight fork rewrite. Upstream compared the project against the
    /// target checkpoint alone (which only holds files changed since the one
    /// before), deleted everything else, and restored binaries as "". Here:
    /// 1. the full file state at the target is rebuilt by applying every
    ///    checkpoint from the root down to it;
    /// 2. only files that some checkpoint in this session recorded are ever
    ///    deleted; files the session never tracked are left alone;
    /// 3. snapshots from older builds that lost binary content are refused;
    /// 4. writes stay inside the project and never go through symlinks.
    pub async fn plan_restore(&self, checkpoint_id: &str) -> Result<RestorePlan> {
        use std::collections::{HashMap, HashSet};
        crate::security::validate_id("checkpoint id", checkpoint_id).map_err(anyhow::Error::msg)?;

        let (checkpoint, _, messages) =
            self.storage
                .load_checkpoint(&self.project_id, &self.session_id, checkpoint_id)?;

        let timeline = self.timeline.read().await.clone();
        let root = timeline
            .root_node
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("This session has no checkpoint timeline"))?;
        let mut chain = Vec::new();
        if !Self::chain_to(root, checkpoint_id, &mut chain) {
            anyhow::bail!("Checkpoint {} is not in this session's timeline", checkpoint_id);
        }
        let mut all_checkpoints = Vec::new();
        Self::collect_checkpoints_from_node(root, &mut all_checkpoints);

        let empty_hash = storage::CheckpointStorage::calculate_file_hash(b"");
        let mut target: HashMap<PathBuf, FileSnapshot> = HashMap::new();
        for id in &chain {
            let (_, snaps, _) = self
                .storage
                .load_checkpoint(&self.project_id, &self.session_id, id)?;
            for snap in snaps {
                if !snap.is_deleted && snap.size > 0 && snap.hash == empty_hash {
                    anyhow::bail!(
                        "{} was saved by an older opcode that lost its contents (binary file); this checkpoint can't be restored safely",
                        snap.file_path.display()
                    );
                }
                let rel = self.safe_rel(&snap.file_path)?;
                target.insert(rel, snap);
            }
        }

        let mut tracked: HashSet<PathBuf> = target.keys().cloned().collect();
        for c in &all_checkpoints {
            for p in self
                .storage
                .list_snapshot_paths(&self.project_id, &self.session_id, &c.id)?
            {
                if let Ok(rel) = self.safe_rel(&p) {
                    tracked.insert(rel);
                }
            }
        }

        let project_root = self
            .project_path
            .canonicalize()
            .context("Project folder not found")?;
        let mut deletes = Vec::new();
        let mut writes = Vec::new();
        let mut skipped = Vec::new();
        for rel in &tracked {
            if target.get(rel).is_some_and(|s| !s.is_deleted) {
                continue;
            }
            match Self::inside(&project_root, rel) {
                Ok(full) if full.is_file() => deletes.push(rel.clone()),
                Ok(_) => {}
                Err(e) => skipped.push(e.to_string()),
            }
        }
        for (rel, snap) in &target {
            if snap.is_deleted {
                continue;
            }
            match Self::inside(&project_root, rel) {
                Ok(full) => {
                    let same = fs::read(&full)
                        .map(|cur| storage::CheckpointStorage::calculate_file_hash(&cur) == snap.hash)
                        .unwrap_or(false);
                    if !same {
                        writes.push(rel.clone());
                    }
                }
                Err(e) => skipped.push(e.to_string()),
            }
        }
        deletes.sort();
        writes.sort();
        Ok(RestorePlan {
            checkpoint,
            checkpoint_id: checkpoint_id.to_string(),
            messages,
            project_root,
            target,
            deletes,
            writes,
            skipped,
        })
    }

    /// Path inside the project that doesn't pass through a symlink.
    fn inside(project_root: &std::path::Path, rel: &PathBuf) -> Result<PathBuf> {
        let mut cur = project_root.to_path_buf();
        for part in rel.components() {
            cur.push(part);
            if fs::symlink_metadata(&cur).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                anyhow::bail!("{} goes through a symlink, skipped", rel.display());
            }
        }
        Ok(project_root.join(rel))
    }

    /// Carry out a plan from [`plan_restore`].
    pub async fn apply_restore(&self, plan: RestorePlan) -> Result<CheckpointResult> {
        use std::collections::HashSet;
        let RestorePlan { checkpoint, checkpoint_id, messages, project_root, target, deletes, writes, skipped } = plan;
        let mut warnings = skipped;
        let mut files_processed = 0;
        let mut touched_dirs: HashSet<PathBuf> = HashSet::new();

        for rel in &deletes {
            let full = match Self::inside(&project_root, rel) {
                Ok(f) => f,
                Err(e) => {
                    warnings.push(e.to_string());
                    continue;
                }
            };
            if full.is_file() {
                match fs::remove_file(&full) {
                    Ok(_) => {
                        files_processed += 1;
                        if let Some(parent) = full.parent() {
                            touched_dirs.insert(parent.to_path_buf());
                        }
                    }
                    Err(e) => warnings.push(format!("Failed to delete {}: {}", rel.display(), e)),
                }
            }
        }

        for rel in &writes {
            let Some(snap) = target.get(rel) else { continue };
            let full = match Self::inside(&project_root, rel) {
                Ok(f) => f,
                Err(e) => {
                    warnings.push(e.to_string());
                    continue;
                }
            };
            let result = (|| -> Result<()> {
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent).context("Failed to create parent directories")?;
                }
                fs::write(&full, &snap.content).context("Failed to write file")?;
                #[cfg(unix)]
                if let Some(mode) = snap.permissions {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&full, std::fs::Permissions::from_mode(mode & 0o777))
                        .context("Failed to set file permissions")?;
                }
                Ok(())
            })();
            match result {
                Ok(_) => files_processed += 1,
                Err(e) => warnings.push(format!("Failed to restore {}: {}", rel.display(), e)),
            }
        }

        // Remove folders left empty by deletions, never the project root.
        for dir in touched_dirs {
            let mut cur = dir;
            while cur != project_root && cur.starts_with(&project_root) {
                let empty = fs::read_dir(&cur).map(|mut d| d.next().is_none()).unwrap_or(false);
                if !empty || fs::remove_dir(&cur).is_err() {
                    break;
                }
                match cur.parent() {
                    Some(p) => cur = p.to_path_buf(),
                    None => break,
                }
            }
        }

        let mut current_messages = self.current_messages.write().await;
        current_messages.clear();
        for line in messages.lines() {
            current_messages.push(line.to_string());
        }

        let mut timeline = self.timeline.write().await;
        timeline.current_checkpoint_id = Some(checkpoint_id);

        let mut tracker = self.file_tracker.write().await;
        tracker.tracked_files.clear();
        for (rel, snap) in &target {
            if !snap.is_deleted {
                tracker.tracked_files.insert(
                    rel.clone(),
                    FileState {
                        last_hash: snap.hash.clone(),
                        is_modified: false,
                        last_modified: Utc::now(),
                        exists: true,
                    },
                );
            }
        }

        Ok(CheckpointResult {
            checkpoint,
            files_processed,
            warnings,
        })
    }

    /// Plan and apply a restore with no confirmation (tests and internal use;
    /// the Tauri commands confirm the plan with the user first).
    pub async fn restore_checkpoint(&self, checkpoint_id: &str) -> Result<CheckpointResult> {
        let plan = self.plan_restore(checkpoint_id).await?;
        self.apply_restore(plan).await
    }

    /// Get the current timeline
    pub async fn get_timeline(&self) -> SessionTimeline {
        self.timeline.read().await.clone()
    }

    /// List all checkpoints
    pub async fn list_checkpoints(&self) -> Vec<Checkpoint> {
        let timeline = self.timeline.read().await;
        let mut checkpoints = Vec::new();

        if let Some(root) = &timeline.root_node {
            Self::collect_checkpoints_from_node(root, &mut checkpoints);
        }

        checkpoints
    }

    /// Recursively collect checkpoints from timeline tree
    fn collect_checkpoints_from_node(
        node: &super::TimelineNode,
        checkpoints: &mut Vec<Checkpoint>,
    ) {
        checkpoints.push(node.checkpoint.clone());
        for child in &node.children {
            Self::collect_checkpoints_from_node(child, checkpoints);
        }
    }

    /// Fork from a checkpoint
    pub async fn fork_from_checkpoint(
        &self,
        checkpoint_id: &str,
        description: Option<String>,
    ) -> Result<CheckpointResult> {
        // Load the checkpoint to fork from
        let (_base_checkpoint, _, _) =
            self.storage
                .load_checkpoint(&self.project_id, &self.session_id, checkpoint_id)?;

        // Restore to that checkpoint first
        self.restore_checkpoint(checkpoint_id).await?;

        // Create a new checkpoint with the fork
        let fork_description =
            description.unwrap_or_else(|| format!("Fork from checkpoint {}", &checkpoint_id[..8]));

        self.create_checkpoint(Some(fork_description), Some(checkpoint_id.to_string()))
            .await
    }

    /// Check if auto-checkpoint should be triggered
    pub async fn should_auto_checkpoint(&self, message: &str) -> bool {
        let timeline = self.timeline.read().await;

        if !timeline.auto_checkpoint_enabled {
            return false;
        }

        match timeline.checkpoint_strategy {
            CheckpointStrategy::Manual => false,
            CheckpointStrategy::PerPrompt => {
                // Check if message is a user prompt
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(message) {
                    msg.get("type").and_then(|t| t.as_str()) == Some("user")
                } else {
                    false
                }
            }
            CheckpointStrategy::PerToolUse => {
                // Check if message contains tool use
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(message) {
                    if let Some(content) = msg
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .and_then(|c| c.as_array())
                    {
                        content.iter().any(|item| {
                            item.get("type").and_then(|t| t.as_str()) == Some("tool_use")
                        })
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            CheckpointStrategy::Smart => {
                // Smart strategy: checkpoint after destructive operations
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(message) {
                    if let Some(content) = msg
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .and_then(|c| c.as_array())
                    {
                        content.iter().any(|item| {
                            if item.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
                                let tool_name =
                                    item.get("name").and_then(|n| n.as_str()).unwrap_or("");
                                matches!(
                                    tool_name.to_lowercase().as_str(),
                                    "write" | "edit" | "multiedit" | "bash" | "rm" | "delete"
                                )
                            } else {
                                false
                            }
                        })
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        }
    }

    /// Update checkpoint settings
    pub async fn update_settings(
        &self,
        auto_checkpoint_enabled: bool,
        checkpoint_strategy: CheckpointStrategy,
    ) -> Result<()> {
        let mut timeline = self.timeline.write().await;
        timeline.auto_checkpoint_enabled = auto_checkpoint_enabled;
        timeline.checkpoint_strategy = checkpoint_strategy;

        // Save updated timeline
        let claude_dir = self.storage.claude_dir.clone();
        let paths = CheckpointPaths::new(&claude_dir, &self.project_id, &self.session_id);
        self.storage
            .save_timeline(&paths.timeline_file, &timeline)?;

        Ok(())
    }

    /// Get files modified since a given timestamp
    pub async fn get_files_modified_since(&self, since: DateTime<Utc>) -> Vec<PathBuf> {
        let tracker = self.file_tracker.read().await;
        tracker
            .tracked_files
            .iter()
            .filter(|(_, state)| state.last_modified > since && state.is_modified)
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Get the last modification time of any tracked file
    pub async fn get_last_modification_time(&self) -> Option<DateTime<Utc>> {
        let tracker = self.file_tracker.read().await;
        tracker
            .tracked_files
            .values()
            .map(|state| state.last_modified)
            .max()
    }
}

#[cfg(test)]
mod restore_tests {
    use super::*;

    /// RatKnight fork: the cases upstream's restore got wrong.
    #[tokio::test]
    async fn restore_keeps_unchanged_and_untracked_files_and_binaries() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_dir = tmp.path().join("claude");
        let project = tmp.path().join("project");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::create_dir_all(project.join("sub")).unwrap();
        let binary: Vec<u8> = (0u8..=255).cycle().take(4096).collect();
        fs::write(project.join("a.txt"), "original").unwrap();
        fs::write(project.join("sub/untouched.txt"), "never changes").unwrap();
        fs::write(project.join("img.bin"), &binary).unwrap();

        let m = CheckpointManager::new("proj".into(), "sess".into(), project.clone(), claude_dir)
            .await
            .unwrap();
        let cp1 = m.create_checkpoint(Some("one".into()), None).await.unwrap().checkpoint.id;

        // Claude edits a.txt (absolute path, like its tools report) and adds new.txt.
        fs::write(project.join("a.txt"), "changed").unwrap();
        fs::write(project.join("new.txt"), "added later").unwrap();
        m.track_file_modification(project.join("a.txt").to_str().unwrap()).await.unwrap();
        let cp2 = m.create_checkpoint(Some("two".into()), None).await.unwrap().checkpoint.id;

        // A file the user makes outside of any checkpoint... is still picked up
        // by the next checkpoint walk, so create it only after the last one.
        fs::write(project.join("mine.txt"), "user file").unwrap();

        let r = m.restore_checkpoint(&cp1).await.unwrap();
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "original");
        assert_eq!(fs::read(project.join("img.bin")).unwrap(), binary);
        assert_eq!(fs::read_to_string(project.join("sub/untouched.txt")).unwrap(), "never changes");
        assert!(!project.join("new.txt").exists(), "file added after cp1 should be removed");
        assert!(project.join("mine.txt").exists(), "never-checkpointed file must be kept");

        // Going forward again: upstream deleted every file not changed in cp2.
        let r = m.restore_checkpoint(&cp2).await.unwrap();
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "changed");
        assert_eq!(fs::read_to_string(project.join("new.txt")).unwrap(), "added later");
        assert_eq!(fs::read_to_string(project.join("sub/untouched.txt")).unwrap(), "never changes");
        assert_eq!(fs::read(project.join("img.bin")).unwrap(), binary);
        assert!(project.join("mine.txt").exists());
    }

    #[tokio::test]
    async fn paths_outside_project_are_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("p");
        fs::create_dir_all(&project).unwrap();
        let m = CheckpointManager::new("proj".into(), "sess".into(), project.clone(), tmp.path().join("c"))
            .await
            .unwrap();
        m.track_file_modification("/etc/passwd").await.unwrap();
        m.track_file_modification("../escape.txt").await.unwrap();
        assert!(m.file_tracker.read().await.tracked_files.is_empty());
        assert!(m.safe_rel(std::path::Path::new("../x")).is_err());
        assert!(m.safe_rel(&project.join("ok/file.txt")).is_ok());
    }
}
