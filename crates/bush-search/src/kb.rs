//! Read-only indexing of the receiver's configured Markdown knowledge base.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    io::Read,
    path::Path,
    time::SystemTime,
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::{
    Result, query,
    schema::{self, Corpus, Cursor, Document},
    source::{epoch_ms, hash_field, identity},
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct KbPassReport {
    pub indexed: usize,
    pub deleted: usize,
    /// The directory was omitted, unavailable, or already indexed at this revision.
    pub skipped: bool,
}

struct MarkdownFile {
    text: String,
    authored_at_ms: Option<i64>,
}

/// Refresh the single configured fleet KB and its glossary mappings.
///
/// A missing directory leaves its last indexed documents and mappings in place.
pub fn index_kb_dir(
    conn: &mut Connection,
    host: &str,
    kb_dir: Option<&Path>,
) -> Result<KbPassReport> {
    let skipped = KbPassReport {
        skipped: true,
        ..Default::default()
    };
    let Some(root) = kb_dir else {
        return Ok(skipped);
    };
    let source_id = identity(&["kb", host]);
    let files = match scan(root) {
        Ok(Some(files)) => files,
        Ok(None) | Err(_) => {
            conn.execute(
                "UPDATE source_cursors SET state='unavailable', received_cursor=NULL, received_at_ms=NULL
                 WHERE source_id=?1 AND scope='fleet' AND state!='unavailable'",
                [&source_id],
            )?;
            return Ok(skipped);
        }
    };
    let revision = revision(&files);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = tx
        .query_row(
            "SELECT 1 FROM source_cursors WHERE source_id=?1 AND scope='fleet' AND state='ready'
             AND received_cursor=?2 AND indexed_cursor=?2",
            params![source_id, revision],
            |_| Ok(()),
        )
        .optional()?;
    if current.is_some() {
        return Ok(skipped);
    }

    let now = epoch_ms(SystemTime::now());
    let cursor = Cursor {
        source_id: &source_id,
        host,
        source_kind: "kb",
        corpus: Corpus::Fleet,
        received_cursor: Some(&revision),
        received_at_ms: now,
        indexed_cursor: Some(&revision),
        indexed_at_ms: now,
        state: "ready",
    };
    let mut aliases = Vec::new();
    let mut keys = BTreeSet::new();
    for (path, file) in &files {
        let glossary = path.eq_ignore_ascii_case("glossary.md");
        let sections = if glossary {
            glossary_sections(&file.text, &mut aliases)
        } else {
            vec![file.text.as_str()]
        };
        for (index, text) in sections.into_iter().enumerate() {
            let (kind, key) = if glossary {
                (
                    "glossary",
                    identity(&["glossary", host, path, &index.to_string()]),
                )
            } else {
                ("kb", identity(&["kb", host, path]))
            };
            schema::upsert(
                &tx,
                &cursor,
                &Document {
                    source_key: &key,
                    kind,
                    thread: None,
                    repo: None,
                    path_or_link: path,
                    authored_at_ms: file.authored_at_ms,
                    text,
                },
            )?;
            keys.insert(key);
        }
    }
    let mut stale = {
        let mut stmt = tx.prepare(
            "SELECT source_key FROM documents WHERE source_id=?1 AND scope='fleet'
             ORDER BY source_key",
        )?;
        stmt.query_map([&source_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    stale.retain(|key| !keys.contains(key));
    for key in &stale {
        schema::delete(&tx, key)?;
    }
    query::write_aliases(&tx, aliases)?;
    schema::write_cursor(&tx, &cursor)?;
    tx.commit()?;
    Ok(KbPassReport {
        indexed: keys.len(),
        deleted: stale.len(),
        skipped: false,
    })
}

fn if_present<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn is_directory(path: &Path) -> io::Result<bool> {
    Ok(if_present(fs::symlink_metadata(path))?.is_some_and(|metadata| metadata.is_dir()))
}

fn scan(root: &Path) -> io::Result<Option<BTreeMap<String, MarkdownFile>>> {
    let mut files = BTreeMap::new();
    let mut directories = vec![(root.to_owned(), String::new())];
    while let Some((directory, prefix)) = directories.pop() {
        if !is_directory(&directory)? {
            continue;
        }
        let Some(entries) = if_present(fs::read_dir(&directory))? else {
            continue;
        };
        for entry in entries {
            let Some(entry) = if_present(entry)? else {
                continue;
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(kind) = if_present(entry.file_type())? else {
                continue;
            };
            if kind.is_dir() && !name.starts_with('.') {
                directories.push((entry.path(), format!("{prefix}{name}/")));
            } else if kind.is_file()
                && !name.starts_with('.')
                && Path::new(name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                && let Some(file) = if_present(read_markdown(&entry.path()))?.flatten()
            {
                files.insert(format!("{prefix}{name}"), file);
            }
        }
    }
    // A disappearing root is an unavailable source, not an empty KB snapshot.
    Ok(is_directory(root)?.then_some(files))
}

fn read_markdown(path: &Path) -> io::Result<Option<MarkdownFile>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Ok(None);
    }
    let mut file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Ok(None);
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(Some(MarkdownFile {
        text,
        authored_at_ms: metadata.modified().ok().and_then(epoch_ms),
    }))
}

fn revision(files: &BTreeMap<String, MarkdownFile>) -> String {
    let mut hash = Sha256::new();
    for (path, file) in files {
        hash_field(&mut hash, path.as_bytes());
        hash_field(&mut hash, file.text.as_bytes());
        let mtime = file.authored_at_ms.map(i64::to_be_bytes);
        hash_field(
            &mut hash,
            mtime.as_ref().map_or(&[], |bytes| bytes.as_slice()),
        );
    }
    hex::encode(hash.finalize())
}

fn glossary_sections<'a>(text: &'a str, aliases: &mut Vec<(&'a str, &'a str)>) -> Vec<&'a str> {
    let mut sections = Vec::new();
    let mut start = 0;
    let mut offset = 0;
    let mut heading = None;
    let mut fence = None;
    for line in text.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let line = line.trim_end();
        let trimmed = line.trim_start();
        let indent = line.bytes().take_while(|&byte| byte == b' ').count();
        let fence_line = if indent <= 3 { &line[indent..] } else { line };
        if let Some((marker, length)) = fence {
            let run = fence_line
                .bytes()
                .take_while(|&byte| byte == marker)
                .count();
            if run >= length && fence_line[run..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if let Some(marker @ (b'`' | b'~')) = fence_line.bytes().next() {
            let run = fence_line
                .bytes()
                .take_while(|&byte| byte == marker)
                .count();
            let rest = &fence_line[run..];
            let valid_open = if marker == b'`' {
                !rest.contains('`')
            } else {
                !rest.contains("~~~")
            };
            if run >= 3 && valid_open {
                fence = Some((marker, run));
                continue;
            }
        }

        if let Some(title) = line
            .strip_prefix("## ")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !text[start..line_start].trim().is_empty() {
                sections.push(&text[start..line_start]);
            }
            start = line_start;
            heading = Some(title);
        } else if let Some(target) = heading
            && let Some(values) = ["Aliases:", "**Aliases:**", "**Aliases.**"]
                .into_iter()
                .find_map(|prefix| trimmed.strip_prefix(prefix))
        {
            aliases.extend(
                values
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|alias| (alias, target)),
            );
        }
    }
    if sections.is_empty() || !text[start..].trim().is_empty() {
        sections.push(&text[start..]);
    }
    sections
}
