//! Сверка библиотеки сервера с диском и с Navidrome — список для разбора до переключения.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use anyhow::Result;

use super::Library;
use super::navidrome::Snapshot;
use crate::db::Db;

struct OurTrack {
    id: String,
    path: String,
    album_id: String,
    album: String,
    album_artist: String,
    created_at: String,
}

pub fn compare(db: &Db, lib: &Library) -> Result<String> {
    let mut out = String::new();
    let (tracks, albums, artists): (i64, i64, i64) = db.with(|c| {
        Ok(c.query_row(
            "SELECT (SELECT count(*) FROM tracks WHERE missing = 0),
                    (SELECT count(*) FROM albums WHERE missing = 0),
                    (SELECT count(*) FROM artists WHERE missing = 0)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?)
    })?;
    writeln!(
        out,
        "Библиотека сервера: треков {tracks}, альбомов {albums}, исполнителей {artists}"
    )?;

    let ours: Vec<OurTrack> = db.with(|c| {
        let mut s = c.prepare(
            "SELECT id, path, album_id, album, album_artist, created_at FROM tracks WHERE missing = 0",
        )?;
        let rows = s.query_map([], |r| {
            Ok(OurTrack {
                id: r.get(0)?,
                path: r.get(1)?,
                album_id: r.get(2)?,
                album: r.get(3)?,
                album_artist: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    })?;
    let our_paths: BTreeSet<&str> = ours.iter().map(|t| t.path.as_str()).collect();

    // Файлы на диске, которых нет в библиотеке (не прочитались или появились после сканирования).
    let mut on_disk_only = Vec::new();
    for entry in walkdir::WalkDir::new(&lib.music_dir).into_iter().flatten() {
        if entry.file_type().is_file()
            && super::is_audio(entry.path())
            && let Some(rel) = entry
                .path()
                .strip_prefix(&lib.music_dir)
                .ok()
                .and_then(|p| p.to_str())
            && !our_paths.contains(rel)
        {
            on_disk_only.push(rel.to_owned());
        }
    }
    on_disk_only.sort();
    list(
        &mut out,
        "Файлы на диске, которых нет в библиотеке",
        &on_disk_only,
    )?;

    let Some(nav_db) = &lib.navidrome_db else {
        writeln!(
            out,
            "\nБаза Navidrome не задана — сверка с Navidrome пропущена."
        )?;
        return Ok(out);
    };
    let snapshot = Snapshot::load(nav_db, &lib.work_dir)?;
    let nav_live: BTreeSet<&str> = snapshot
        .tracks
        .iter()
        .filter(|(_, t)| !t.missing)
        .map(|(p, _)| p.as_str())
        .collect();
    writeln!(out, "\nNavidrome: живых треков {}", nav_live.len())?;

    let nav_only: Vec<String> = nav_live
        .iter()
        .filter(|p| !our_paths.contains(**p))
        .map(|p| p.to_string())
        .collect();
    list(
        &mut out,
        "Треки Navidrome, которых нет у сервера",
        &nav_only,
    )?;
    let ours_only: Vec<String> = ours
        .iter()
        .filter(|t| !nav_live.contains(t.path.as_str()))
        .map(|t| t.path.clone())
        .collect();
    list(
        &mut out,
        "Треки сервера, которых нет у Navidrome",
        &ours_only,
    )?;

    let mut same_id = 0;
    let mut same_created = 0;
    let mut known = 0;
    let mut other_id = Vec::new();
    for t in &ours {
        if let Some(nav) = snapshot.tracks.get(&t.path) {
            known += 1;
            if nav.id == t.id {
                same_id += 1;
            } else {
                other_id.push(format!(
                    "{} (у сервера {}, у Navidrome {})",
                    t.path, t.id, nav.id
                ));
            }
            if nav.created_at.as_deref() == Some(t.created_at.as_str()) {
                same_created += 1;
            }
        }
    }
    writeln!(
        out,
        "\nИдентификаторы треков совпадают у {same_id} из {known} знакомых Navidrome, даты добавления — у {same_created}"
    )?;
    list(&mut out, "Треки с другим идентификатором", &other_id)?;

    // Сборка альбомов: какие альбомы Navidrome попали в каждый наш альбом и наоборот.
    let mut ours_to_nav: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut nav_to_ours: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    let mut names: HashMap<&str, String> = HashMap::new();
    for t in &ours {
        if let Some(nav) = snapshot
            .tracks
            .get(&t.path)
            .filter(|n| !n.album_id.is_empty())
        {
            ours_to_nav
                .entry(&t.album_id)
                .or_default()
                .insert(&nav.album_id);
            nav_to_ours
                .entry(&nav.album_id)
                .or_default()
                .insert(&t.album_id);
        }
        names
            .entry(&t.album_id)
            .or_insert_with(|| format!("{} — {}", t.album_artist, t.album));
    }
    let merged: Vec<String> = ours_to_nav
        .iter()
        .filter(|(_, navs)| navs.len() > 1)
        .map(|(ours, navs)| {
            format!(
                "{} [{}] собран из альбомов Navidrome {}",
                names[ours],
                ours,
                navs.iter().copied().collect::<Vec<_>>().join(", ")
            )
        })
        .collect();
    list(
        &mut out,
        "Альбомы сервера, собранные из нескольких альбомов Navidrome",
        &merged,
    )?;
    let mut split: Vec<String> = nav_to_ours
        .iter()
        .filter(|(_, o)| o.len() > 1)
        .map(|(nav, o)| {
            let parts: Vec<String> = o
                .iter()
                .map(|id| format!("{} [{}]", names[id], id))
                .collect();
            format!("альбом Navidrome {nav} разделён: {}", parts.join("; "))
        })
        .collect();
    split.sort();
    list(&mut out, "Альбомы Navidrome, разделённые у сервера", &split)?;
    let other_album_id: Vec<String> = ours_to_nav
        .iter()
        .filter(|(ours, navs)| navs.len() == 1 && !navs.contains(**ours))
        .map(|(ours, navs)| {
            format!(
                "{} [{}], у Navidrome {}",
                names[ours],
                ours,
                navs.iter().next().unwrap()
            )
        })
        .collect();
    list(
        &mut out,
        "Альбомы с другим идентификатором",
        &other_album_id,
    )?;
    Ok(out)
}

fn list(out: &mut String, title: &str, items: &[String]) -> std::fmt::Result {
    writeln!(out, "\n{title}: {}", items.len())?;
    for item in items {
        writeln!(out, "  {item}")?;
    }
    Ok(())
}
