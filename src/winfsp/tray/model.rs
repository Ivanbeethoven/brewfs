//! Pure notification transitions shared by the mounted tray, preview and replay.
use super::super::control::protocol::{LockState, LockStatus, LockView};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Blocked,
    Stale,
    Released,
    Brief,
    Unknown,
    Multiple,
    Offline,
    Online,
}

#[derive(Clone, Debug)]
pub(super) struct Notice {
    pub kind: Kind,
    pub title: &'static str,
    pub text: String,
}

#[derive(Default)]
pub(super) struct History {
    seen: HashMap<(i64, u64), LockState>,
    offline: bool,
    last_files: String,
}

// Keep the filename and extension visible within the 255 UTF-16 unit
// shell limit. The list retains the original, copyable path.
fn shorten(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_owned();
    }
    let tail: String = value.chars().rev().take(limit / 2).collect();
    format!(
        "{}…{}",
        value
            .chars()
            .take(limit - limit / 2 - 1)
            .collect::<String>(),
        tail.chars().rev().collect::<String>()
    )
}

fn filenames(rows: &[&LockView], status: &LockStatus) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut labels = Vec::new();
    for row in rows.iter().take(3) {
        let (dir, name) = row.path.rsplit_once('/').unwrap_or(("", &row.path));
        let duplicate = status
            .entries
            .iter()
            .any(|other| other.ino != row.ino && other.path.rsplit('/').next() == Some(name));
        let mut label = shorten(name, if rows.len() == 1 { 48 } else { 19 });
        if duplicate {
            let parent = if dir.is_empty() { "/" } else { dir };
            label.push_str(&format!(
                "（{}）",
                shorten(parent, if rows.len() == 1 { 24 } else { 10 })
            ));
        }
        labels.push(label);
    }
    let rest = if rows.len() > 3 {
        format!(" 等 {} 个文件", rows.len())
    } else {
        String::new()
    };
    format!("文件名　{}{}\n", labels.join("、"), rest)
}

impl History {
    pub fn update(&mut self, status: Option<&LockStatus>, now: i64) -> Option<Notice> {
        let Some(status) = status else {
            return (!std::mem::replace(&mut self.offline, true)).then(|| Notice {
                kind: Kind::Offline,
                title: "连接中断，文件状态未知",
                text: format!(
                    "{}正在重试。请保留本地草稿，暂时不要覆盖原文件。",
                    self.last_files
                ),
            });
        };
        let recovered = std::mem::take(&mut self.offline);
        let mut active = HashMap::new();
        let mut changes = Vec::new();
        let mut changed_files = Vec::new();
        let mut tracked = Vec::new();
        let mut stale = Vec::new();
        for row in &status.entries {
            if row.state == LockState::Mine {
                continue;
            }
            let key = (row.ino, row.event);
            let old = self.seen.get(&key).copied();
            active.insert(key, row.state);
            if row.state == LockState::VersionConflict {
                if old.is_none() {
                    stale.push(row);
                }
                continue;
            }
            if row.state != LockState::Released {
                tracked.push(row);
            }
            let notice = match (old, row.state) {
                (None, LockState::Blocked) => {
                    let who = if row.owner.is_empty() {
                        "其他客户端"
                    } else {
                        &row.owner
                    };
                    Notice {
                        kind: Kind::Blocked,
                        title: "文件正在被编辑",
                        text: format!("{} 正在占用。可尝试只读打开或另存副本。", shorten(who, 32)),
                    }
                }
                (Some(LockState::Blocked | LockState::Unknown), LockState::Released) => Notice {
                    kind: Kind::Released,
                    title: "文件占用已解除",
                    text: "请重新打开最新版本，确认后再编辑。".into(),
                },
                (None, LockState::Released) if now.saturating_sub(row.since_ms) < 5000 => Notice {
                    kind: Kind::Brief,
                    title: "刚才的写入冲突已解除",
                    text: "请核对最新版本后重试。".into(),
                },
                (None | Some(LockState::Blocked), LockState::Unknown) => Notice {
                    kind: Kind::Unknown,
                    title: "暂时无法确认文件占用状态",
                    text: "请保留本地副本，等待状态更新。".into(),
                },
                _ => continue,
            };
            changed_files.push(row);
            changes.push(notice);
        }
        self.seen = active;
        self.last_files = filenames(&tracked, status);
        // Never bury Save As instructions in an unrelated release summary.
        if !stale.is_empty() {
            return Some(Notice {
                kind: Kind::Stale,
                title: "文件已更新，已阻止覆盖",
                text: format!(
                    "{}请先将当前草稿另存为副本，再重新打开原文件核对更改。",
                    filenames(&stale, status)
                ),
            });
        }
        let mut notice = match changes.len() {
            0 if recovered => Some(Notice {
                kind: Kind::Online,
                title: "连接已恢复",
                text: format!("{}请查看文件占用列表，确认后再编辑。", self.last_files),
            }),
            0 => None,
            1 => changes.pop(),
            count => Some(Notice {
                kind: Kind::Multiple,
                title: "多个文件的占用状态变化",
                text: format!("共 {count} 个文件。点击通知查看文件列表和占用端。"),
            }),
        }?;
        if !changed_files.is_empty() {
            notice
                .text
                .insert_str(0, &filenames(&changed_files, status));
        }
        Some(notice)
    }
}

pub(super) const STEPS: usize = 8;
pub(super) fn sample(step: usize, now: i64) -> Option<LockStatus> {
    let row = |ino, state, path: &str, age| LockView {
        ino,
        state,
        path: path.into(),
        owner: "小林 · PC-02".into(),
        since_ms: now - age,
        event: ino as u64,
    };
    use LockState::*;
    let mut entries = vec![row(1, Mine, "/项目/会议纪要.docx", 180000)];
    match step {
        0 | 5 => entries.push(row(2, Blocked, "/项目/预算.xlsx", 9000)),
        1 => entries.push(row(2, Released, "/项目/预算.xlsx", 9000)),
        2 => entries.push(row(3, Released, "/项目/进度表.xlsx", 700)),
        3 => entries.push(row(4, Unknown, "/项目/合同.docx", 7000)),
        4 => return None,
        7 => entries.push(row(7, VersionConflict, "/项目/报价单.xlsx", 0)),
        _ => {
            entries.push(row(5, Blocked, "/项目/报价单.xlsx", 8000));
            entries.push(row(6, Blocked, "/项目/设计稿.pdf", 8000));
        }
    }
    Some(LockStatus {
        pid: 0,
        mount_point: "Z:".into(),
        started_at_ms: 1,
        enabled: true,
        partial: false,
        entries,
    })
}

// The preview can be entered at any step, including the release transition.
pub(super) fn preview(step: usize, now: i64) -> (Option<LockStatus>, Notice) {
    let mut history = History::default();
    if step == 1 || step == 4 || step == 5 {
        history.update(sample(0, now).as_ref(), now);
    }
    if step == 5 {
        history.update(None, now);
    }
    let frame = sample(step, now);
    let notice = history
        .update(frame.as_ref(), now)
        .expect("every preview step has a notice");
    (frame, notice)
}

pub(super) fn check() -> anyhow::Result<()> {
    use Kind::*;
    let now = 1_000_000;
    for (index, expected) in [
        Blocked, Released, Brief, Unknown, Offline, Online, Multiple, Stale,
    ]
    .into_iter()
    .enumerate()
    {
        let notice = preview(index, now).1;
        anyhow::ensure!(notice.kind == expected && notice.text.starts_with("文件名　"));
    }
    let mut conflict = sample(7, now).unwrap();
    conflict.entries.extend(sample(6, now).unwrap().entries);
    let mut mixed = History::default();
    let warning = mixed.update(Some(&conflict), now).unwrap();
    anyhow::ensure!(
        warning.kind == Stale
            && warning.text.contains("报价单.xlsx")
            && warning.text.contains("另存为副本")
    );
    anyhow::ensure!(mixed.update(Some(&conflict), now).is_none());
    let mut same = sample(6, now).unwrap();
    same.entries[2].path = "/归档/报价单.xlsx".into();
    let multiple = History::default().update(Some(&same), now).unwrap();
    anyhow::ensure!(
        multiple.text.contains("报价单.xlsx（/项目）")
            && multiple.text.contains("报价单.xlsx（/归档）")
    );
    same.entries[1].path = format!("/项目/{}.xlsx", "设计📁".repeat(100));
    let long = History::default().update(Some(&same), now).unwrap();
    anyhow::ensure!(long.text.lines().next().unwrap().contains("…") && long.text.contains(".xlsx"));
    anyhow::ensure!(long.text.encode_utf16().count() <= 255);
    let mut history = History::default();
    let mut frame = sample(0, now).unwrap();
    anyhow::ensure!(history.update(Some(&frame), now).unwrap().kind == Blocked);
    anyhow::ensure!(history.update(Some(&frame), now).is_none());
    anyhow::ensure!(history.update(None, now).unwrap().kind == Offline);
    anyhow::ensure!(history.update(None, now).is_none());
    frame.entries[1].state = LockState::Unknown;
    anyhow::ensure!(history.update(Some(&frame), now).unwrap().kind == Unknown);
    frame.entries[1].state = LockState::Released;
    anyhow::ensure!(history.update(Some(&frame), now).unwrap().kind == Released);
    anyhow::ensure!(history.update(Some(&frame), now).is_none());
    anyhow::ensure!(History::default().update(Some(&frame), now).is_none());
    Ok(())
}
