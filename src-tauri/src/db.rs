use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::models::*;
use crate::secret;

const SCHEMA_VERSION: i64 = 3;

/// Marker SQLite writes at the start of an unencrypted database file.
const PLAINTEXT_HEADER: &[u8; 16] = b"SQLite format 3\0";

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS groups (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    color TEXT,
    sort INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS ssh_keys (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    key_type TEXT NOT NULL,
    public_key TEXT NOT NULL,
    fingerprint TEXT NOT NULL DEFAULT '',
    comment TEXT,
    private_key_enc TEXT NOT NULL,
    passphrase_enc TEXT,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS hosts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    label TEXT NOT NULL,
    hostname TEXT NOT NULL,
    port INTEGER NOT NULL DEFAULT 22,
    username TEXT NOT NULL,
    protocol TEXT NOT NULL DEFAULT 'ssh',
    os TEXT,
    auth_type TEXT NOT NULL DEFAULT 'password',
    password_enc TEXT,
    key_id INTEGER,
    group_id INTEGER,
    tags TEXT NOT NULL DEFAULT '',
    color TEXT,
    favorite INTEGER NOT NULL DEFAULT 0,
    startup_command TEXT,
    keepalive_secs INTEGER NOT NULL DEFAULT 20,
    auto_reconnect INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER
);
CREATE TABLE IF NOT EXISTS snippets (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    label TEXT NOT NULL,
    command TEXT NOT NULL,
    tags TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS known_hosts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    endpoint TEXT NOT NULL UNIQUE,
    key_type TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    added_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS port_forwards (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    host_id INTEGER NOT NULL,
    label TEXT NOT NULL,
    kind TEXT NOT NULL,
    listen_host TEXT NOT NULL DEFAULT '127.0.0.1',
    listen_port INTEGER NOT NULL,
    target_host TEXT,
    target_port INTEGER,
    auto_start INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_hosts_group ON hosts(group_id);
CREATE INDEX IF NOT EXISTS idx_forwards_host ON port_forwards(host_id);
"#;

pub struct Db {
    conn: Mutex<Connection>,
    path: PathBuf,
    /// SQLCipher key literal for the open connection, `None` while locked.
    key: Mutex<Option<String>>,
    locked: AtomicBool,
}

fn tags_from_str(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_string())
        .collect()
}

fn tags_to_str(tags: &[String]) -> String {
    tags.iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(",")
}

/// `ALTER TABLE ... ADD COLUMN` that tolerates a column which already exists, so
/// migrations stay idempotent if a previous run was interrupted.
fn add_column_if_missing(conn: &Connection, table: &str, column: &str, decl: &str) {
    let present = conn
        .query_row(
            "SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2",
            params![table, column],
            |_| Ok(()),
        )
        .is_ok();
    if !present {
        let _ = conn.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {decl};"
        ));
    }
}

fn host_from_row(row: &Row<'_>) -> rusqlite::Result<Host> {
    let tags: String = row.get("tags")?;
    let port: i64 = row.get("port")?;
    let keepalive: i64 = row.get("keepalive_secs")?;
    let password_enc: Option<String> = row.get("password_enc")?;
    Ok(Host {
        id: row.get("id")?,
        label: row.get("label")?,
        hostname: row.get("hostname")?,
        port: port.clamp(1, 65535) as u16,
        username: row.get("username")?,
        protocol: row
            .get::<_, Option<String>>("protocol")?
            .unwrap_or_else(|| "ssh".into()),
        os: row.get("os")?,
        auth_type: row.get("auth_type")?,
        has_password: password_enc.is_some(),
        key_id: row.get("key_id")?,
        group_id: row.get("group_id")?,
        tags: tags_from_str(&tags),
        color: row.get("color")?,
        favorite: row.get::<_, i64>("favorite")? != 0,
        startup_command: row.get("startup_command")?,
        keepalive_secs: keepalive.clamp(5, 300) as u32,
        auto_reconnect: row.get::<_, i64>("auto_reconnect")? != 0,
        created_at: row.get("created_at")?,
        last_used_at: row.get("last_used_at")?,
    })
}

impl Db {
    /// Open the database.
    ///
    /// `key` is the SQLCipher key literal. When it is `None` the app starts
    /// locked: an empty in-memory database with the current schema stands in
    /// until `unlock` swaps in the real, encrypted file.
    pub fn open(path: &Path, key: Option<&str>) -> DbResult<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        match key {
            Some(key) => {
                let conn = open_encrypted(path, key)?;
                Ok(Self {
                    conn: Mutex::new(conn),
                    path: path.to_path_buf(),
                    key: Mutex::new(Some(key.to_string())),
                    locked: AtomicBool::new(false),
                })
            }
            None => Ok(Self {
                conn: Mutex::new(placeholder()?),
                path: path.to_path_buf(),
                key: Mutex::new(None),
                locked: AtomicBool::new(true),
            }),
        }
    }

    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::SeqCst)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Replace the placeholder with the real database, encrypted with `key`.
    pub fn unlock(&self, key: &str) -> DbResult<()> {
        let conn = open_encrypted(&self.path, key)?;
        *self.conn.lock().unwrap() = conn;
        *self.key.lock().unwrap() = Some(key.to_string());
        self.locked.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Drop the open connection and fall back to the empty placeholder. Closing
    /// the connection checkpoints and removes the WAL, so nothing readable is
    /// left behind on disk.
    pub fn lock(&self) -> DbResult<()> {
        let fresh = placeholder()?;
        *self.conn.lock().unwrap() = fresh;
        *self.key.lock().unwrap() = None;
        self.locked.store(true, Ordering::SeqCst);
        Ok(())
    }
}

fn apply_pragmas(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )
}

fn migrate(conn: &Connection) -> DbResult<()> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if version >= SCHEMA_VERSION {
        return Ok(());
    }
    conn.execute_batch(SCHEMA_SQL)
        .map_err(|e| format!("create schema: {e}"))?;

    // Always ensure the additive columns exist rather than gating on the
    // recorded version: `sqlcipher_export` does not carry `user_version`, so a
    // freshly encrypted copy of an old database reports 0 while still holding
    // the old columns.
    add_column_if_missing(conn, "hosts", "protocol", "TEXT NOT NULL DEFAULT 'ssh'");
    add_column_if_missing(conn, "hosts", "os", "TEXT");

    conn.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(|e| e.to_string())
}

/// Empty stand-in used while the workspace is locked.
fn placeholder() -> DbResult<Connection> {
    let conn = Connection::open_in_memory().map_err(|e| e.to_string())?;
    conn.execute_batch(SCHEMA_SQL)
        .map_err(|e| format!("create schema: {e}"))?;
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

fn open_encrypted(path: &Path, key: &str) -> DbResult<Connection> {
    let conn = Connection::open(path).map_err(|e| format!("open database: {e}"))?;
    // `PRAGMA key` has to be the first statement on the connection and needs the
    // raw `x'..'` form, so it cannot go through `pragma_update`.
    conn.execute_batch(&format!("PRAGMA key = \"{key}\";"))
        .map_err(|e| format!("Could not unlock the database: {e}"))?;
    // Touch the schema now so a wrong key fails here with a clear message.
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
        r.get::<_, i64>(0)
    })
    .map_err(|_| {
        "Could not open the workspace Ã¢â‚¬â€ the key is wrong or the file is damaged".to_string()
    })?;
    apply_pragmas(&conn).map_err(|e| e.to_string())?;
    migrate(&conn)?;
    Ok(conn)
}

/// True when the file still uses the plaintext SQLite header.
fn is_plaintext_database(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 16];
    file.read_exact(&mut header).is_ok() && &header == PLAINTEXT_HEADER
}

/// Convert a database written by an older build into a SQLCipher-encrypted one.
pub fn encrypt_existing(path: &Path, key: &str) -> DbResult<()> {
    if !path.exists() || !is_plaintext_database(path) {
        return Ok(());
    }
    let encrypted = path.with_extension("db.enc");
    let _ = std::fs::remove_file(&encrypted);

    {
        let plain = Connection::open(path).map_err(|e| e.to_string())?;
        // Fold any WAL content into the main file before exporting.
        let _ = plain.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        let target = encrypted.display().to_string().replace('\'', "''");
        plain
            .execute_batch(&format!(
                "ATTACH DATABASE '{target}' AS encrypted KEY \"{key}\";
                 SELECT sqlcipher_export('encrypted');
                 DETACH DATABASE encrypted;"
            ))
            .map_err(|e| format!("Could not encrypt the workspace: {e}"))?;
    }

    // Prove the copy is readable with this key before the plaintext file is
    // replaced, so a failed export can never lose the workspace.
    {
        let check = Connection::open(&encrypted).map_err(|e| e.to_string())?;
        check
            .execute_batch(&format!("PRAGMA key = \"{key}\";"))
            .map_err(|e| e.to_string())?;
        check
            .query_row("SELECT count(*) FROM hosts", [], |r| r.get::<_, i64>(0))
            .map_err(|e| format!("The encrypted copy could not be verified: {e}"))?;
    }

    for suffix in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{suffix}", path.display()));
        let _ = std::fs::remove_file(side);
    }
    std::fs::rename(&encrypted, path)
        .map_err(|e| format!("Could not replace the workspace file: {e}"))?;
    Ok(())
}

// ------------------------------- groups -------------------------------

impl Db {
    pub fn list_groups(&self) -> DbResult<Vec<Group>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT g.id, g.name, g.color, g.sort,
                        (SELECT COUNT(*) FROM hosts h WHERE h.group_id = g.id) AS host_count
                 FROM groups g ORDER BY g.sort ASC, g.name COLLATE NOCASE ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok(Group {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    color: row.get(2)?,
                    sort: row.get(3)?,
                    host_count: row.get(4)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub fn save_group(&self, input: GroupInput) -> DbResult<Group> {
        let name = input.name.trim();
        if name.is_empty() {
            return Err("Group name is required".into());
        }
        let conn = self.conn.lock().unwrap();
        let id = match input.id {
            Some(id) => {
                conn.execute(
                    "UPDATE groups SET name = ?1, color = ?2, sort = COALESCE(?3, sort) WHERE id = ?4",
                    params![name, input.color, input.sort, id],
                )
                .map_err(|e| e.to_string())?;
                id
            }
            None => {
                let sort = input.sort.unwrap_or_else(|| {
                    conn.query_row("SELECT COALESCE(MAX(sort), 0) + 1 FROM groups", [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .unwrap_or(0)
                });
                conn.execute(
                    "INSERT INTO groups (name, color, sort, created_at) VALUES (?1, ?2, ?3, ?4)",
                    params![name, input.color, sort, now_ts()],
                )
                .map_err(|e| e.to_string())?;
                conn.last_insert_rowid()
            }
        };
        conn.query_row(
            "SELECT g.id, g.name, g.color, g.sort,
                    (SELECT COUNT(*) FROM hosts h WHERE h.group_id = g.id) AS host_count
             FROM groups g WHERE g.id = ?1",
            params![id],
            |row| {
                Ok(Group {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    color: row.get(2)?,
                    sort: row.get(3)?,
                    host_count: row.get(4)?,
                })
            },
        )
        .map_err(|e| e.to_string())
    }

    pub fn delete_group(&self, id: i64) -> DbResult<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE hosts SET group_id = NULL WHERE group_id = ?1",
            params![id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM groups WHERE id = ?1", params![id])
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }
}

// -------------------------------- hosts --------------------------------

impl Db {
    pub fn list_hosts(&self) -> DbResult<Vec<Host>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT * FROM hosts
                 ORDER BY favorite DESC, label COLLATE NOCASE ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], host_from_row)
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub fn get_host(&self, id: i64) -> DbResult<Host> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT * FROM hosts WHERE id = ?1",
            params![id],
            host_from_row,
        )
        .optional()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Host not found".to_string())
    }

    pub fn resolve_auth(&self, host_id: i64) -> DbResult<ResolvedAuth> {
        let conn = self.conn.lock().unwrap();
        let (username, auth_type, password_enc, key_id): (
            String,
            String,
            Option<String>,
            Option<i64>,
        ) = conn
            .query_row(
                "SELECT username, auth_type, password_enc, key_id FROM hosts WHERE id = ?1",
                params![host_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Host not found".to_string())?;

        let password = match password_enc {
            Some(enc) if !enc.is_empty() => Some(secret::unseal_str(&enc)?),
            _ => None,
        };

        let (mut private_key, mut passphrase) = (None, None);
        if auth_type == "key" {
            if let Some(key_id) = key_id {
                let row: Option<(String, Option<String>)> = conn
                    .query_row(
                        "SELECT private_key_enc, passphrase_enc FROM ssh_keys WHERE id = ?1",
                        params![key_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                let row = row.ok_or_else(|| "Selected SSH key no longer exists".to_string())?;
                private_key = Some(secret::unseal_str(&row.0)?);
                if let Some(enc) = row.1.filter(|p| !p.is_empty()) {
                    passphrase = Some(secret::unseal_str(&enc)?);
                }
            } else {
                return Err("This host uses SSH key authentication but no key is selected".into());
            }
        }

        Ok(ResolvedAuth {
            username,
            password,
            private_key,
            passphrase,
        })
    }

    /// Decrypt the stored password for a host, for the "show password" action.
    pub fn host_password(&self, id: i64) -> DbResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let enc: Option<Option<String>> = conn
            .query_row(
                "SELECT password_enc FROM hosts WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let enc = enc.ok_or_else(|| "Host not found".to_string())?;
        match enc.filter(|value| !value.is_empty()) {
            Some(value) => secret::unseal_str(&value).map(Some),
            None => Ok(None),
        }
    }

    /// Decrypt the stored private key for the "show key" action.
    pub fn key_private(&self, id: i64) -> DbResult<String> {
        let conn = self.conn.lock().unwrap();
        let enc: Option<String> = conn
            .query_row(
                "SELECT private_key_enc FROM ssh_keys WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        secret::unseal_str(&enc.ok_or_else(|| "Key not found".to_string())?)
    }

    pub fn save_host(&self, input: HostInput) -> DbResult<Host> {
        let label = if input.label.trim().is_empty() {
            input.hostname.trim().to_string()
        } else {
            input.label.trim().to_string()
        };
        let hostname = input.hostname.trim();
        if hostname.is_empty() {
            return Err("Hostname is required".into());
        }
        if input.username.trim().is_empty() {
            return Err("Username is required".into());
        }
        let protocol = match input.protocol.as_deref() {
            Some("ftp") => "ftp",
            _ => "ssh",
        };
        let auth_type = if protocol == "ssh" && input.auth_type == "key" {
            "key"
        } else {
            "password"
        };
        let tags = tags_to_str(input.tags.as_deref().unwrap_or(&[]));

        let password_enc = match &input.password {
            None => None, // keep existing
            Some(pw) if pw.is_empty() => Some(String::new()),
            Some(pw) => Some(secret::seal_str(pw)?),
        };

        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let id = match input.id {
            Some(id) => {
                let existing: Option<Option<String>> = tx
                    .query_row(
                        "SELECT password_enc FROM hosts WHERE id = ?1",
                        params![id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                let existing = existing.ok_or_else(|| "Host not found".to_string())?;
                let final_enc = password_enc.unwrap_or_else(|| existing.unwrap_or_default());
                tx.execute(
                    "UPDATE hosts SET label=?1, hostname=?2, port=?3, username=?4,
                        protocol=?5,
                        os=CASE WHEN hostname=?2 AND port=?3 AND username=?4 AND protocol=?5
                                THEN os ELSE NULL END,
                        auth_type=?6, key_id=?7, group_id=?8, tags=?9, color=?10,
                        startup_command=?11, keepalive_secs=?12, auto_reconnect=?13,
                        password_enc=NULLIF(?14, '')
                     WHERE id=?15",
                    params![
                        label,
                        hostname,
                        input.port.max(1),
                        input.username.trim(),
                        protocol,
                        auth_type,
                        if protocol == "ssh" {
                            input.key_id
                        } else {
                            None
                        },
                        input.group_id,
                        tags,
                        input.color,
                        input.startup_command.filter(|s| !s.trim().is_empty()),
                        input.keepalive_secs.unwrap_or(20).clamp(5, 300),
                        input.auto_reconnect.unwrap_or(true) as i64,
                        final_enc,
                        id
                    ],
                )
                .map_err(|e| e.to_string())?;
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO hosts (label, hostname, port, username, protocol, auth_type,
                        password_enc, key_id, group_id, tags, color, favorite, startup_command,
                        keepalive_secs, auto_reconnect, created_at)
                     VALUES (?1,?2,?3,?4,?5,?6,NULLIF(?7,''),?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                    params![
                        label,
                        hostname,
                        input.port.max(1),
                        input.username.trim(),
                        protocol,
                        auth_type,
                        password_enc.unwrap_or_default(),
                        if protocol == "ssh" {
                            input.key_id
                        } else {
                            None
                        },
                        input.group_id,
                        tags,
                        input.color,
                        input.favorite.unwrap_or(false) as i64,
                        input.startup_command.filter(|s| !s.trim().is_empty()),
                        input.keepalive_secs.unwrap_or(20).clamp(5, 300),
                        input.auto_reconnect.unwrap_or(true) as i64,
                        now_ts()
                    ],
                )
                .map_err(|e| e.to_string())?;
                tx.last_insert_rowid()
            }
        };
        tx.commit().map_err(|e| e.to_string())?;
        drop(conn);
        self.get_host(id)
    }

    pub fn set_host_favorite(&self, id: i64, favorite: bool) -> DbResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE hosts SET favorite = ?1 WHERE id = ?2",
            params![favorite as i64, id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn mark_host_used(&self, id: i64) -> DbResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE hosts SET last_used_at = ?1 WHERE id = ?2",
            params![now_ts(), id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn set_host_os(&self, id: i64, os: &str) -> DbResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE hosts SET os = ?1 WHERE id = ?2",
            params![os.trim(), id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn delete_host(&self, id: i64) -> DbResult<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM hosts WHERE id = ?1", params![id])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM port_forwards WHERE host_id = ?1", params![id])
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }
}

// --------------------------------- keys ---------------------------------

impl Db {
    pub fn list_keys(&self) -> DbResult<Vec<KeyEntry>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, name, key_type, public_key, fingerprint, comment,
                        (passphrase_enc IS NOT NULL AND passphrase_enc != '') AS has_pass, created_at
                 FROM ssh_keys ORDER BY name COLLATE NOCASE ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok(KeyEntry {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    key_type: row.get(2)?,
                    public_key: row.get(3)?,
                    fingerprint: row.get(4)?,
                    comment: row.get(5)?,
                    has_passphrase: row.get::<_, i64>(6)? != 0,
                    created_at: row.get(7)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_key(
        &self,
        name: &str,
        key_type: &str,
        public_key: &str,
        fingerprint: &str,
        private_key: &str,
        passphrase: Option<&str>,
        comment: Option<&str>,
    ) -> DbResult<KeyEntry> {
        let conn = self.conn.lock().unwrap();
        let private_enc = secret::seal_str(private_key)?;
        let pass_enc = match passphrase.filter(|p| !p.is_empty()) {
            Some(p) => Some(secret::seal_str(p)?),
            None => None,
        };
        conn.execute(
            "INSERT INTO ssh_keys (name, key_type, public_key, fingerprint, comment,
                private_key_enc, passphrase_enc, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                name.trim(),
                key_type,
                public_key.trim(),
                fingerprint,
                comment,
                private_enc,
                pass_enc,
                now_ts()
            ],
        )
        .map_err(|e| e.to_string())?;
        let id = conn.last_insert_rowid();
        drop(conn);
        self.list_keys()?
            .into_iter()
            .find(|k| k.id == id)
            .ok_or_else(|| "key not found after insert".to_string())
    }

    pub fn delete_key(&self, id: i64) -> DbResult<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE hosts SET key_id = NULL WHERE key_id = ?1",
            params![id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM ssh_keys WHERE id = ?1", params![id])
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }
}

// ------------------------------- snippets -------------------------------

impl Db {
    pub fn list_snippets(&self) -> DbResult<Vec<Snippet>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT id, label, command, tags, created_at FROM snippets ORDER BY label COLLATE NOCASE")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                let tags: String = row.get(3)?;
                Ok(Snippet {
                    id: row.get(0)?,
                    label: row.get(1)?,
                    command: row.get(2)?,
                    tags: tags_from_str(&tags),
                    created_at: row.get(4)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub fn save_snippet(&self, input: SnippetInput) -> DbResult<Snippet> {
        if input.label.trim().is_empty() {
            return Err("Snippet label is required".into());
        }
        if input.command.trim().is_empty() {
            return Err("Snippet command is required".into());
        }
        let tags = tags_to_str(input.tags.as_deref().unwrap_or(&[]));
        let conn = self.conn.lock().unwrap();
        let id = match input.id {
            Some(id) => {
                conn.execute(
                    "UPDATE snippets SET label=?1, command=?2, tags=?3 WHERE id=?4",
                    params![input.label.trim(), input.command, tags, id],
                )
                .map_err(|e| e.to_string())?;
                id
            }
            None => {
                conn.execute(
                    "INSERT INTO snippets (label, command, tags, created_at) VALUES (?1,?2,?3,?4)",
                    params![input.label.trim(), input.command, tags, now_ts()],
                )
                .map_err(|e| e.to_string())?;
                conn.last_insert_rowid()
            }
        };
        drop(conn);
        self.list_snippets()?
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| "snippet not found after save".to_string())
    }

    pub fn delete_snippet(&self, id: i64) -> DbResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM snippets WHERE id = ?1", params![id])
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

// ------------------------------ known hosts ------------------------------

impl Db {
    pub fn known_hosts_map(&self) -> DbResult<HashMap<String, KnownHostEntry>> {
        let list = self.list_known_hosts()?;
        Ok(list.into_iter().map(|k| (k.endpoint.clone(), k)).collect())
    }

    pub fn list_known_hosts(&self) -> DbResult<Vec<KnownHostEntry>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT id, endpoint, key_type, fingerprint, added_at FROM known_hosts ORDER BY endpoint")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok(KnownHostEntry {
                    id: row.get(0)?,
                    endpoint: row.get(1)?,
                    key_type: row.get(2)?,
                    fingerprint: row.get(3)?,
                    added_at: row.get(4)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub fn upsert_known_host(
        &self,
        endpoint: &str,
        key_type: &str,
        fingerprint: &str,
    ) -> DbResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO known_hosts (endpoint, key_type, fingerprint, added_at)
             VALUES (?1,?2,?3,?4)
             ON CONFLICT(endpoint) DO UPDATE SET key_type=excluded.key_type,
                fingerprint=excluded.fingerprint, added_at=excluded.added_at",
            params![endpoint, key_type, fingerprint, now_ts()],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn delete_known_host(&self, id: i64) -> DbResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM known_hosts WHERE id = ?1", params![id])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn delete_known_host_endpoint(&self, endpoint: &str) -> DbResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM known_hosts WHERE endpoint = ?1",
            params![endpoint],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }
}

// ------------------------------ forwards ------------------------------

impl Db {
    pub fn list_forwards(&self) -> DbResult<Vec<PortForward>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT * FROM port_forwards ORDER BY label COLLATE NOCASE ASC")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                let listen_port: i64 = row.get("listen_port")?;
                let target_port: Option<i64> = row.get("target_port")?;
                Ok(PortForward {
                    id: row.get("id")?,
                    host_id: row.get("host_id")?,
                    label: row.get("label")?,
                    kind: row.get("kind")?,
                    listen_host: row.get("listen_host")?,
                    listen_port: listen_port.clamp(1, 65535) as u16,
                    target_host: row.get("target_host")?,
                    target_port: target_port.map(|p| p.clamp(1, 65535) as u16),
                    auto_start: row.get::<_, i64>("auto_start")? != 0,
                    created_at: row.get("created_at")?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub fn get_forward(&self, id: i64) -> DbResult<PortForward> {
        self.list_forwards()?
            .into_iter()
            .find(|f| f.id == id)
            .ok_or_else(|| "Port forward not found".to_string())
    }

    pub fn save_forward(&self, input: PortForwardInput) -> DbResult<PortForward> {
        let kind = match input.kind.as_str() {
            "local" | "remote" | "dynamic" => input.kind.as_str(),
            _ => return Err("Unknown forward type".into()),
        };
        if input.label.trim().is_empty() {
            return Err("Forward label is required".into());
        }
        if kind != "dynamic"
            && (input.target_host.as_deref().unwrap_or("").trim().is_empty()
                || input.target_port.unwrap_or(0) == 0)
        {
            return Err("Target host and port are required".into());
        }
        let conn = self.conn.lock().unwrap();
        let id = match input.id {
            Some(id) => {
                conn.execute(
                    "UPDATE port_forwards SET host_id=?1, label=?2, kind=?3, listen_host=?4,
                        listen_port=?5, target_host=?6, target_port=?7, auto_start=?8 WHERE id=?9",
                    params![
                        input.host_id,
                        input.label.trim(),
                        kind,
                        input.listen_host.trim(),
                        input.listen_port,
                        input.target_host.filter(|s| !s.trim().is_empty()),
                        input.target_port,
                        input.auto_start.unwrap_or(false) as i64,
                        id
                    ],
                )
                .map_err(|e| e.to_string())?;
                id
            }
            None => {
                conn.execute(
                    "INSERT INTO port_forwards (host_id, label, kind, listen_host, listen_port,
                        target_host, target_port, auto_start, created_at)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![
                        input.host_id,
                        input.label.trim(),
                        kind,
                        input.listen_host.trim(),
                        input.listen_port,
                        input.target_host.filter(|s| !s.trim().is_empty()),
                        input.target_port,
                        input.auto_start.unwrap_or(false) as i64,
                        now_ts()
                    ],
                )
                .map_err(|e| e.to_string())?;
                conn.last_insert_rowid()
            }
        };
        drop(conn);
        self.get_forward(id)
    }

    pub fn delete_forward(&self, id: i64) -> DbResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM port_forwards WHERE id = ?1", params![id])
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

// ------------------------------- settings -------------------------------

impl Db {
    pub fn get_settings(&self) -> DbResult<Settings> {
        let conn = self.conn.lock().unwrap();
        let raw: Option<String> = conn
            .query_row("SELECT value FROM settings WHERE key = 'app'", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|e| e.to_string())?;
        match raw {
            Some(json) => serde_json::from_str(&json).or_else(|_| Ok(Settings::default())),
            None => Ok(Settings::default()),
        }
    }

    pub fn save_settings(&self, settings: &Settings) -> DbResult<()> {
        let json = serde_json::to_string(settings).map_err(|e| e.to_string())?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('app', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![json],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }
}


#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rusqlite::Connection;

    use super::{encrypt_existing, is_plaintext_database, Db};
    use crate::vault;

    fn temp_db(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "terminion-test-{tag}-{}.db",
            uuid::Uuid::new_v4()
        ))
    }

    fn cleanup(path: &std::path::Path) {
        for suffix in ["", "-wal", "-shm", ".enc"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    fn columns(path: &std::path::Path, table: &str, key: Option<&str>) -> Vec<String> {
        let conn = Connection::open(path).unwrap();
        if let Some(key) = key {
            conn.execute_batch(&format!("PRAGMA key = \"{key}\";")).unwrap();
        }
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info(?1)")
            .unwrap();
        stmt.query_map([table], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    fn write_v1_database(path: &PathBuf) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE hosts (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                label TEXT NOT NULL,
                hostname TEXT NOT NULL,
                port INTEGER NOT NULL DEFAULT 22,
                username TEXT NOT NULL,
                auth_type TEXT NOT NULL DEFAULT 'password',
                password_enc TEXT,
                key_id INTEGER,
                group_id INTEGER,
                tags TEXT NOT NULL DEFAULT '',
                color TEXT,
                favorite INTEGER NOT NULL DEFAULT 0,
                startup_command TEXT,
                keepalive_secs INTEGER NOT NULL DEFAULT 20,
                auto_reconnect INTEGER NOT NULL DEFAULT 1,
                created_at INTEGER NOT NULL,
                last_used_at INTEGER
            );
            INSERT INTO hosts (label, hostname, username, created_at)
                VALUES ('old', 'example.com', 'root', 0);
            PRAGMA user_version = 1;
            "#,
        )
        .unwrap();
    }

    #[test]
    fn plaintext_databases_are_recognised() {
        let path = temp_db("header");
        write_v1_database(&path);
        assert!(is_plaintext_database(&path));
        cleanup(&path);
    }

    #[test]
    fn plaintext_database_is_encrypted_and_migrated() {
        let path = temp_db("migrate");
        write_v1_database(&path);

        let key = vault::sqlcipher_key(&vault::new_data_key().unwrap());
        encrypt_existing(&path, &key).unwrap();
        assert!(!is_plaintext_database(&path), "file should be encrypted now");

        let db = Db::open(&path, Some(&key)).unwrap();
        let hosts = db.list_hosts().unwrap();
        assert_eq!(hosts.len(), 1, "the existing row must survive");
        assert_eq!(hosts[0].protocol, "ssh");
        assert!(hosts[0].os.is_none());
        let cols = columns(&path, "hosts", Some(&key));
        assert!(cols.contains(&"protocol".to_string()));
        assert!(cols.contains(&"os".to_string()));

        drop(db);
        cleanup(&path);
    }

    #[test]
    fn encrypted_database_round_trips_and_locks() {
        let path = temp_db("enc");
        let key = vault::sqlcipher_key(&vault::new_data_key().unwrap());

        let db = Db::open(&path, Some(&key)).unwrap();
        db.save_group(crate::models::GroupInput {
            id: None,
            name: "Work".into(),
            color: None,
            sort: None,
        })
        .unwrap();
        assert_eq!(db.list_groups().unwrap().len(), 1);

        // While locked the workspace is empty; unlocking brings it back.
        db.lock().unwrap();
        assert!(db.is_locked());
        assert!(db.list_groups().unwrap().is_empty());
        db.unlock(&key).unwrap();
        assert!(!db.is_locked());
        assert_eq!(db.list_groups().unwrap().len(), 1);
        drop(db);

        // A different key must not open the file.
        let wrong = vault::sqlcipher_key(&vault::new_data_key().unwrap());
        assert!(Db::open(&path, Some(&wrong)).is_err());

        cleanup(&path);
    }

    #[test]
    fn locked_placeholder_answers_queries_with_empty_results() {
        let path = temp_db("locked");
        let db = Db::open(&path, None).unwrap();
        assert!(db.is_locked());
        assert!(db.list_hosts().unwrap().is_empty());
        assert!(db.list_groups().unwrap().is_empty());
        assert!(db.get_settings().unwrap().theme == "dark");
        cleanup(&path);
    }
}
