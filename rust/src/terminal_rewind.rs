//! Terminal selection and confirmation for rewind. File and conversation restoration stay
//! separate so choosing one does not implicitly change the other.

use crate::{
    terminal_auth::{choose, printable},
    workbench,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use freehand_rs::{session::Session, snapshots};
use std::io::Write;
use tempfile::NamedTempFile;

pub struct Rewind {
    pub message: String,
    pub draft: Option<(String, Vec<NamedTempFile>)>,
}

async fn restore_files(session: &Session, id: &str) -> Result<bool> {
    let paths = snapshots::preview_restore(session, id).await?;
    if paths.is_empty() {
        return Ok(false);
    }
    let mut conflicts = Vec::new();
    let mut selected = Vec::new();
    for file in paths {
        ensure!(!file.blocked, "cannot restore excluded path {}", file.path);
        if file.conflict {
            conflicts.push(file.path.clone());
        }
        selected.push(file.path);
    }
    if !conflicts.is_empty() {
        println!(
            "These files have overlapping edits:\n  {}",
            conflicts
                .iter()
                .map(|p| printable(p))
                .collect::<Vec<_>>()
                .join("\n  ")
        );
        if choose(
            "Replace only the conflicting files?",
            &["No, keep them", "Yes, replace conflicts"],
        )? != Some(1)
        {
            return Ok(false);
        }
    }
    snapshots::restore_selected(session, Some(id), &selected, false, &conflicts).await?;
    Ok(true)
}

pub async fn undo(session: &Session) -> Result<String> {
    if snapshots::can_put_back(session) {
        let options = [
            "Continue undoing earlier changes",
            "Put files back from the last undo",
        ];
        match choose("There is a recovery copy from the last undo.", &options)? {
            Some(1) => {
                snapshots::put_back(session).await?;
                return Ok("Put files back.".into());
            }
            Some(0) => (),
            _ => return Ok("Kept the files.".into()),
        }
    }
    let entries = snapshots::list(session)?;
    let Some(entry) = entries.last() else {
        return Ok("Nothing to undo in this session.".into());
    };
    let paths = snapshots::changed_paths(session, &entry.id).await?;
    if paths.is_empty() {
        return Ok("No recorded file changes to undo.".into());
    }
    println!("Restore files to before ‘{}’?", printable(&entry.label));
    for path in &paths {
        println!("  {}", printable(path));
    }
    if choose(
        "Undo these changes?",
        &["No, keep them", "Yes, restore these files"],
    )? == Some(1)
        && restore_files(session, &entry.id).await?
    {
        return Ok(format!("Restored files from snapshot {}.", entry.id));
    }
    Ok("Kept the files.".into())
}

pub async fn rewind(session: &mut Session) -> Result<Rewind> {
    let points = session.rewind_points()?;
    if points.is_empty() {
        return Ok(Rewind {
            message: "Nothing to rewind yet.".into(),
            draft: None,
        });
    }
    let rows: Vec<_> = points
        .iter()
        .map(|point| point["text"].as_str().unwrap_or("(message)"))
        .collect();
    let cancelled = || Rewind {
        message: "Rewind cancelled.".into(),
        draft: None,
    };
    let Some(index) = choose("Rewind to before which message?", &rows)? else {
        return Ok(cancelled());
    };
    let turn = points[index]["turn"]
        .as_u64()
        .context("invalid conversation turn")? as usize;
    let entries = snapshots::list(session)?;
    let snapshot = entries
        .iter()
        .find(|row| row.turn.is_some_and(|number| number >= turn));
    let labels: &[&str] = if snapshot.is_some() {
        &[
            "Never mind",
            "Restore conversation",
            "Restore code",
            "Restore code and conversation",
        ]
    } else {
        &["Never mind", "Restore conversation"]
    };
    let choice = choose("What should be restored?", labels)?.unwrap_or(0);
    if choice == 0 {
        return Ok(cancelled());
    }
    let conversation = (choice != 2)
        .then(|| prepare_conversation(session, turn))
        .transpose()?;
    if let Some(entry) = snapshot.filter(|_| choice >= 2) {
        if !restore_files(session, &entry.id).await? {
            return Ok(cancelled());
        }
    }
    let draft = if let Some((plan, text, files)) = conversation {
        session.rewind_conversation(plan)?;
        Some((text, files))
    } else {
        None
    };
    Ok(Rewind {
        message: "Rewound to before the selected message.".into(),
        draft,
    })
}

fn prepare_conversation(
    session: &Session,
    turn: usize,
) -> Result<(
    freehand_rs::session::ConversationRewind,
    String,
    Vec<NamedTempFile>,
)> {
    let plan = session.plan_rewind(turn)?;
    let item = session.turn_item(turn)?;
    let mut files = Vec::new();
    for (mime, data) in workbench::image_parts(&item) {
        let extension = match mime {
            "image/png" => ".png",
            "image/jpeg" => ".jpg",
            "image/gif" => ".gif",
            "image/webp" => ".webp",
            _ => continue,
        };
        let mut file = tempfile::Builder::new().suffix(extension).tempfile()?;
        file.write_all(&STANDARD.decode(data)?)?;
        files.push(file);
    }
    Ok((plan, Session::turn_text(&item), files))
}

#[cfg(test)]
mod tests {
    use super::*;
    use freehand_rs::{config::Config, context};
    use serde_json::json;

    #[test]
    fn archived_rewind_preserves_the_selected_text_and_attachment() {
        let tmp = tempfile::tempdir().unwrap();
        let mut session = Session::create(
            tmp.path(),
            tmp.path().to_owned(),
            Config::new(Default::default(), Default::default(), false).unwrap(),
        )
        .unwrap();
        session.items = vec![
            json!({"role":"user","content":[{"type":"input_text","text":"archived question"},
                {"type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgo="}]}),
            json!({"role":"assistant","content":"first reply"}),
            json!({"role":"user","content":"latest"}),
            json!({"role":"assistant","content":"latest reply"}),
        ];
        session.save().unwrap();
        context::trim(&mut session, 1).unwrap();
        assert_eq!(session.rewind_points().unwrap()[0]["archived"], true);
        let (plan, text, attachments) = prepare_conversation(&session, 0).unwrap();
        session.rewind_conversation(plan).unwrap();
        assert_eq!(text, "archived question");
        assert_eq!(attachments.len(), 1);
        assert_eq!(
            std::fs::read(attachments[0].path()).unwrap(),
            b"\x89PNG\r\n\x1a\n"
        );
        assert!(session.items.is_empty());
    }
}
