use std::collections::BTreeSet;

use anyhow::Result;
use rusqlite::{Connection, Statement, params};

use crate::{
    ui_template::{self, Candidates, Request},
    view_sources::templates::Inventory,
};

pub(super) fn create_tables(db: &Connection) -> Result<()> {
    db.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS ui_template_source (
             path TEXT PRIMARY KEY,
             filename TEXT NOT NULL,
             web_path TEXT NOT NULL,
             alias TEXT,
             module_file TEXT,
             theme_module TEXT,
             fallback_root TEXT,
             area TEXT,
             theme TEXT
         );
         CREATE INDEX IF NOT EXISTS ui_template_filename ON ui_template_source(filename);
         CREATE TABLE IF NOT EXISTS ui_template_incomplete (path TEXT PRIMARY KEY);
         COMMIT;",
    )?;
    Ok(())
}

pub(super) fn reconcile(
    db: &Connection,
    inventory: Inventory,
    expired: impl Fn() -> bool,
) -> Result<bool> {
    let mut stale = paths(db, "SELECT path FROM ui_template_source")?;
    let mut store = db.prepare_cached(
        "INSERT INTO ui_template_source VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(path) DO UPDATE SET filename=excluded.filename, web_path=excluded.web_path,
           alias=excluded.alias, module_file=excluded.module_file, theme_module=excluded.theme_module,
           fallback_root=excluded.fallback_root, area=excluded.area, theme=excluded.theme
         WHERE ui_template_source.filename IS NOT excluded.filename
            OR ui_template_source.web_path IS NOT excluded.web_path
            OR ui_template_source.alias IS NOT excluded.alias
            OR ui_template_source.module_file IS NOT excluded.module_file
            OR ui_template_source.theme_module IS NOT excluded.theme_module
            OR ui_template_source.fallback_root IS NOT excluded.fallback_root
            OR ui_template_source.area IS NOT excluded.area
            OR ui_template_source.theme IS NOT excluded.theme",
    )?;
    for (path, file) in inventory.files {
        if expired() {
            return Ok(false);
        }
        stale.remove(&path);
        let location = file.location;
        let name = basename(&file.web_path);
        let alias = file
            .web_path
            .strip_prefix("template/")
            .or_else(|| file.web_path.strip_prefix("templates/"));
        store.execute(params![
            path,
            name,
            file.web_path,
            alias,
            location.module_file,
            location.module_hint,
            file.fallback_root,
            location.area,
            location.theme
        ])?;
    }
    for path in stale {
        db.execute("DELETE FROM ui_template_source WHERE path = ?1", [path])?;
    }
    let previous = paths(db, "SELECT path FROM ui_template_incomplete")?;
    for path in previous.difference(&inventory.incomplete) {
        db.execute("DELETE FROM ui_template_incomplete WHERE path = ?1", [path])?;
    }
    for path in inventory.incomplete.difference(&previous) {
        db.execute("INSERT INTO ui_template_incomplete VALUES (?1)", [path])?;
    }
    Ok(!expired())
}

fn paths(db: &Connection, sql: &str) -> Result<BTreeSet<String>> {
    let mut stmt = db.prepare_cached(sql)?;
    Ok(stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn query(db: &Connection, request: &Request<'_>) -> Result<Candidates> {
    let (paths, total) = if let Some((module, relative)) = request.qualified() {
        let path = ui_template::html_path(relative);
        let (app_code, vendor) = ui_template::fallback_roots(module);
        let mut stmt = db.prepare_cached(
            "WITH matches AS (
                 SELECT t.path, t.theme_module = ?3 AS theme,
                     t.fallback_root IN (?4, ?5) AS fallback,
                     EXISTS (SELECT 1 FROM module m WHERE m.source = t.module_file AND m.name = ?3) AS registered
                 FROM ui_template_source t
                 WHERE t.filename = ?1 AND (t.web_path = ?2 OR t.alias = ?2)
             )
             SELECT path, count(*) OVER ()
             FROM matches
             WHERE theme OR registered OR (fallback AND NOT EXISTS (SELECT 1 FROM matches WHERE registered))
             ORDER BY path LIMIT ?6",
        )?;
        candidates(
            &mut stmt,
            params![
                basename(&path),
                path,
                module,
                app_code,
                vendor,
                ui_template::LIMIT
            ],
        )?
    } else {
        let path = ui_template::html_path(&request.normalized);
        let mut stmt = db.prepare_cached(
            "SELECT path, count(*) OVER ()
             FROM ui_template_source
             WHERE filename = ?1 AND (path = ?2 OR substr(path, -length(?2)-1) = '/' || ?2)
             ORDER BY path LIMIT ?3",
        )?;
        candidates(
            &mut stmt,
            params![basename(&path), path, ui_template::LIMIT],
        )?
    };
    let mut stmt =
        db.prepare_cached("SELECT path FROM ui_template_incomplete ORDER BY path LIMIT ?1")?;
    let incomplete = stmt
        .query_map([ui_template::LIMIT], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Candidates {
        total,
        paths,
        incomplete,
    })
}

fn basename(path: &str) -> &str {
    path.rsplit('/')
        .next()
        .expect("template paths have a basename")
}

fn candidates(
    stmt: &mut Statement<'_>,
    params: impl rusqlite::Params,
) -> Result<(Vec<String>, usize)> {
    let mut rows = stmt.query(params)?;
    let mut paths = Vec::new();
    let mut total = 0;
    while let Some(row) = rows.next()? {
        paths.push(row.get(0)?);
        total = row.get(1)?;
    }
    Ok((paths, total))
}
