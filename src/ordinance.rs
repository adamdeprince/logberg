use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use rusqlite::Connection;

use crate::model::{Edit, OrdinanceItem, Widget, WidgetBody};
use crate::store;

pub fn validate(
    conn: &Connection,
    edits: &[Edit],
    widgets: &BTreeMap<&str, &Widget>,
) -> Result<()> {
    let mut edits = edits
        .iter()
        .filter(|edit| edit.kind == "ordinance_item")
        .peekable();
    if edits.peek().is_none() {
        return Ok(());
    }
    let mut items = BTreeMap::new();
    for object in store::list(conn, "ordinance_item")? {
        let item = serde_json::from_value::<OrdinanceItem>(object.value)?;
        items.insert(object.id, item);
    }
    for edit in edits {
        if let Some(value) = &edit.value {
            let item: OrdinanceItem = serde_json::from_value(value.clone())?;
            ensure!(
                widgets
                    .get(item.widget.as_str())
                    .is_some_and(|widget| matches!(widget.body, WidgetBody::Ordinances)),
                "The ordinances widget is missing or unpublished"
            );
            items.insert(edit.target.clone(), item);
        } else {
            items.remove(&edit.target);
        }
    }
    let mut checked = BTreeSet::new();
    for id in items.keys() {
        let mut seen = BTreeSet::new();
        let mut ancestor = Some(id.as_str());
        while let Some(id) = ancestor {
            if checked.contains(id) {
                break;
            }
            ensure!(
                seen.insert(id),
                "Ordinance sections cannot contain themselves"
            );
            let entry = &items[id];
            ancestor = entry.parent.as_deref();
            if let Some(parent) = ancestor {
                let parent = items
                    .get(parent)
                    .context("An ordinance item is missing its parent section")?;
                ensure!(
                    parent.widget == entry.widget,
                    "Keep each parent section and its items in the same ordinances widget"
                );
            }
        }
        checked.extend(seen);
    }
    Ok(())
}

pub struct Outline {
    pub items: BTreeMap<String, OrdinanceItem>,
    children: BTreeMap<Option<String>, Vec<String>>,
    positions: BTreeMap<String, usize>,
}

impl Outline {
    pub fn load(conn: &Connection, widget: &str) -> Result<Self> {
        let mut stmt = conn.prepare(
            "SELECT id,value FROM objects WHERE kind='ordinance_item'
             AND json_extract(value,'$.widget')=?1",
        )?;
        let mut rows = stmt.query([widget])?;
        let mut items = BTreeMap::new();
        let mut children = BTreeMap::<_, Vec<String>>::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let item: OrdinanceItem = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
            children
                .entry(item.parent.clone())
                .or_default()
                .push(id.clone());
            items.insert(id, item);
        }
        let mut positions = BTreeMap::new();
        for siblings in children.values_mut() {
            siblings.sort_unstable_by(|a, b| {
                items[a]
                    .position
                    .cmp(&items[b].position)
                    .then_with(|| a.cmp(b))
            });
            for (index, id) in siblings.iter().enumerate() {
                positions.insert(id.clone(), index + 1);
            }
        }
        Ok(Self {
            items,
            children,
            positions,
        })
    }

    pub fn children(&self, parent: Option<&str>) -> &[String] {
        self.children
            .get(&parent.map(str::to_owned))
            .map_or(&[], Vec::as_slice)
    }

    pub fn ancestors<'a>(&'a self, id: &str) -> Vec<&'a str> {
        let mut ids = Vec::new();
        let mut parent = self.items.get(id).and_then(|item| item.parent.as_deref());
        while let Some(id) = parent {
            ids.push(id);
            parent = self.items[id].parent.as_deref();
        }
        ids.reverse();
        ids
    }

    pub fn number(&self, id: &str) -> String {
        self.ancestors(id)
            .into_iter()
            .chain([id])
            .map(|id| self.positions[id].to_string())
            .collect::<Vec<_>>()
            .join(".")
    }
}
