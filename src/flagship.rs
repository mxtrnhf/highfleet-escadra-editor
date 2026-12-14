//! Applies the top-level `flagship` list to the `.seria` design files on disk.
//!
//! HighFleet reads a design's flagship flag from `m_flagship=true` in the
//! `Creature` block of its `.seria` file (only `Sevastopol` and `Varyag` ship
//! with it in vanilla). `ShipDesign_LoadFromFile` (`0x14024db5e`) zeroes
//! `m_flagship` / `m_prize` (`word ptr [creature + 0xc18]`) whenever a design is
//! loaded through Shipworks, so an edited flagship loses the flag. HEE writes
//! the flag back into the file on every start instead of patching game memory.
//!
//! Native evidence (Steam 1.163):
//! - `Creature_RegisterProperties` (`0x140074913`) registers `m_flagship`
//!   (`Creature + 0xc18`, `bool`) next to `m_prize` (`+0xc19`).
//! - `ISerializable::Deserialize` (`0x14018fa40`) matches every `name=value`
//!   line against the registered property names, so the line's position inside
//!   the `Creature` block does not matter, and a missing line leaves the
//!   property at its cleared default.
//! - Readers of `+0xc18`: `displayShipCards` (`0x14006920a`, appends
//!   `@{animation=flagship_star}`), `Screen_UpdateLevelSeria` (`0x1402b1c97`,
//!   `TUTORIAL_NOFLAGSHIP` when no fleet member is a flagship), and
//!   `mainDialogWithChoices` (`0x1400aba8e`, skips flagships in its choice list).

use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::pool_math::resolve_design_files;

/// The `Creature` block starts with this exact line.
const CREATURE_CLASSNAME_LINE: &[u8] = b"m_classname=Creature";
const FLAGSHIP_KEY: &[u8] = b"m_flagship=";
const FLAGSHIP_LINE: &[u8] = b"m_flagship=true";

/// Writes `m_flagship=true` into every design named by `config.flagship`.
pub fn apply(config: &Config) {
    if config.flagship.is_empty() {
        return;
    }

    let files = resolve_design_files(config, &config.flagship);
    let mut written = 0usize;
    let mut unchanged = 0usize;
    let mut failed = 0usize;
    for path in &files {
        match mark_design_file(path) {
            Ok(true) => {
                written += 1;
                log::info!(
                    "hf_hee: flagship -> m_flagship=true written to {}",
                    path.display()
                );
            }
            Ok(false) => {
                unchanged += 1;
                log::info!(
                    "hf_hee: flagship -> {} is already a flagship",
                    path.display()
                );
            }
            Err(error) => {
                failed += 1;
                log::error!("hf_hee: flagship -> {}: {error}", path.display());
            }
        }
    }
    log::info!(
        "hf_hee: flagship: {} design file(s) resolved, {written} updated, {unchanged} already set, {failed} failed",
        files.len()
    );
}

/// Marks one `.seria` file, returning whether the file had to be rewritten.
fn mark_design_file(path: &Path) -> Result<bool, String> {
    let data = std::fs::read(path).map_err(|error| format!("cannot read file: {error}"))?;
    let Some(updated) = set_flagship_true(&data)? else {
        return Ok(false);
    };
    write_replacing(path, &updated)?;
    Ok(true)
}

/// Pure rewrite of a `.seria` image: returns `None` when the `Creature` block
/// already carries `m_flagship=true`, otherwise the updated bytes.
///
/// Works on raw bytes because ship designs hold non-UTF-8 text (`m_card_*`).
fn set_flagship_true(data: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let creature_start = find_creature_line(data)
        .ok_or_else(|| "no m_classname=Creature line; not a ship design".to_string())?;

    // Anchor for a new line: `m_playable` or `m_ship_name` of the same block,
    // falling back to the `m_classname` line itself.
    let mut anchor: Option<(usize, usize)> = None;
    let mut playable_anchor: Option<(usize, usize)> = None;
    let mut ship_name_anchor: Option<(usize, usize)> = None;

    let mut pos = creature_start;
    // Depth of nested `{ ... }` blocks inside the `Creature` block; only its own
    // fields (depth 0) are inspected, and a `}` at depth 0 ends the block.
    let mut depth = 0i32;
    while pos < data.len() {
        let line_end = match data[pos..].iter().position(|&byte| byte == b'\n') {
            Some(offset) => pos + offset,
            None => data.len(),
        };
        let content_end = if line_end > pos && data[line_end - 1] == b'\r' {
            line_end - 1
        } else {
            line_end
        };
        let line = &data[pos..content_end];
        let next_pos = if line_end < data.len() {
            line_end + 1
        } else {
            data.len()
        };

        if line == b"{" {
            depth += 1;
            pos = next_pos;
            continue;
        }
        if line == b"}" {
            if depth == 0 {
                break;
            }
            depth -= 1;
            pos = next_pos;
            continue;
        }
        if depth > 0 {
            pos = next_pos;
            continue;
        }

        if line.starts_with(FLAGSHIP_KEY) {
            if &line[FLAGSHIP_KEY.len()..] == b"true" {
                return Ok(None);
            }
            let mut out = Vec::with_capacity(data.len() + FLAGSHIP_LINE.len());
            out.extend_from_slice(&data[..pos]);
            out.extend_from_slice(FLAGSHIP_LINE);
            out.extend_from_slice(&data[content_end..]);
            return Ok(Some(out));
        }
        if playable_anchor.is_none() && line.starts_with(b"m_playable=") {
            playable_anchor = Some((content_end, line_end));
        }
        if ship_name_anchor.is_none() && line.starts_with(b"m_ship_name=") {
            ship_name_anchor = Some((content_end, line_end));
        }
        if pos == creature_start {
            anchor = Some((content_end, line_end));
        }

        pos = next_pos;
    }

    let (content_end, line_end) = playable_anchor
        .or(ship_name_anchor)
        .or(anchor)
        .ok_or_else(|| "cannot locate an insertion point in the Creature block".to_string())?;
    // Reuse the anchor line's own terminator (`\r\n` or `\n`) so CRLF files stay CRLF.
    let after_line = if line_end < data.len() {
        line_end + 1
    } else {
        data.len()
    };
    let terminator: &[u8] = if content_end < line_end {
        &data[content_end..after_line]
    } else {
        b"\r\n"
    };

    let mut out = Vec::with_capacity(data.len() + FLAGSHIP_LINE.len() + terminator.len());
    out.extend_from_slice(&data[..content_end]);
    out.extend_from_slice(terminator);
    out.extend_from_slice(FLAGSHIP_LINE);
    out.extend_from_slice(terminator);
    out.extend_from_slice(&data[after_line..]);
    Ok(Some(out))
}

/// Offset of the `m_classname=Creature` line, which must start and end a line.
fn find_creature_line(data: &[u8]) -> Option<usize> {
    let mut from = 0usize;
    while let Some(offset) = data[from..]
        .windows(CREATURE_CLASSNAME_LINE.len())
        .position(|window| window == CREATURE_CLASSNAME_LINE)
    {
        let start = from + offset;
        let end = start + CREATURE_CLASSNAME_LINE.len();
        let starts_line = start == 0 || data[start - 1] == b'\n';
        let ends_line = end == data.len() || data[end] == b'\n' || data[end] == b'\r';
        if starts_line && ends_line {
            return Some(start);
        }
        from = start + 1;
    }
    None
}

/// Replaces `path` through a temporary file so a failed write cannot truncate a design.
fn write_replacing(path: &Path, data: &[u8]) -> Result<(), String> {
    let mut temp = PathBuf::from(path);
    temp.as_mut_os_string().push(".hee-tmp");
    std::fs::write(&temp, data)
        .map_err(|error| format!("cannot write {}: {error}", temp.display()))?;
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("cannot replace file: {error}"));
    }
    Ok(())
}
