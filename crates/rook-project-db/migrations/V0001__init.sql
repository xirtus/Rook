-- Migration V0001__init.sql

CREATE TABLE IF NOT EXISTS migrations (
    name TEXT PRIMARY KEY,
    applied_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    base_path TEXT,
    settings_json TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS assets (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    src_abs TEXT NOT NULL,
    src_rel TEXT,
    referenced INTEGER NOT NULL DEFAULT 1,
    file_size INTEGER,
    mtime_ns INTEGER,
    width INTEGER,
    height INTEGER,
    duration_frames INTEGER,
    fps_num INTEGER,
    fps_den INTEGER,
    audio_channels INTEGER,
    sample_rate INTEGER,
    duration_seconds REAL,
    codec TEXT,
    bitrate_mbps REAL,
    proxy_path TEXT,
    is_proxy_ready INTEGER NOT NULL DEFAULT 0,
    metadata_json TEXT,
    bit_depth INTEGER,
    is_hdr INTEGER NOT NULL DEFAULT 0,
    is_variable_framerate INTEGER NOT NULL DEFAULT 0,
    notes TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_assets_project_created
    ON assets(project_id, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_assets_project_src
    ON assets(project_id, src_abs);

CREATE TABLE IF NOT EXISTS asset_files (
    id TEXT PRIMARY KEY,
    asset_id TEXT NOT NULL,
    path_abs TEXT NOT NULL,
    kind TEXT,
    created_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
);

CREATE TABLE IF NOT EXISTS cache (
    id TEXT PRIMARY KEY,
    asset_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    path_abs TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS proxies (
    id TEXT PRIMARY KEY,
    asset_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    path_abs TEXT NOT NULL,
    settings_hash TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS usages (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    asset_id TEXT,
    created_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
);

CREATE TABLE IF NOT EXISTS sequences (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    json TEXT,
    created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
    updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
);
