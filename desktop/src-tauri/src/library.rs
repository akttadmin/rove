//! Settings, the script library and saved games. Plain JSON / .luau files in
//! the app's owner-only data folder.
use crate::util;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs, path::PathBuf};

#[derive(Serialize, Deserialize, Clone)]
pub struct ScriptMeta {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub autoexec: bool,
    pub created: u64,
    pub updated: u64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct GameRef {
    pub place_id: u64,
    #[serde(default)]
    pub universe_id: Option<u64>,
    pub name: String,
    #[serde(default)]
    pub creator: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub last_played: u64,
}

pub struct Library {
    dir: PathBuf,
    pub settings: Value,
    pub scripts: Vec<ScriptMeta>,
    pub favorites: Vec<GameRef>,
    pub recents: Vec<GameRef>,
}

pub fn default_settings() -> Value {
    json!({
        "launch": {
            "lightweight": false,
            "physics": true,
            "lua_memory_mib": 64,
            "minutes": 60,
            "stagger_seconds": 6,
            "auto_rejoin": true,
            "endless": true,
            "server_mode": "any"
        },
        "execution": { "autoexec": true, "clear_on_run": false },
        "appearance": { "accent": "lavender", "cursor": true, "grain": true, "reduced_motion": false, "sounds": true },
        "onboarding": { "completed": false, "skipped": false }
    })
}

const WELCOME: &str = r#"-- Welcome to Rove.
-- Pick clients on the right, then press ⌘↵ to run this in every one of them.

local Players = game:GetService("Players")
local me = Players.LocalPlayer

print(("hello from %s in %s"):format(
    me and me.Name or "a sandbox",
    game.PlaceId ~= 0 and tostring(game.PlaceId) or "the local fixture world"
))

local parts = 0
for _, item in workspace:GetDescendants() do
    if item:IsA("BasePart") then
        parts += 1
    end
end

return parts, "parts in workspace"
"#;

impl Library {
    pub fn open(dir: PathBuf) -> Result<Self, String> {
        util::private_dir(&dir.join("scripts"))?;
        let mut settings = default_settings();
        if let Some(saved) = util::read_json(&dir.join("settings.json")) {
            util::merge(&mut settings, &saved);
        }
        let scripts: Vec<ScriptMeta> = util::read_json(&dir.join("scripts.json"))
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let games = util::read_json(&dir.join("games.json")).unwrap_or(json!({}));
        let favorites = serde_json::from_value(games["favorites"].clone()).unwrap_or_default();
        let recents = serde_json::from_value(games["recents"].clone()).unwrap_or_default();
        let mut library = Self { dir, settings, scripts, favorites, recents };
        if library.scripts.is_empty() && !library.dir.join("scripts.json").exists() {
            let meta = library.create("hello world", WELCOME)?;
            library.scripts = vec![meta];
            library.save_scripts()?;
        }
        Ok(library)
    }

    pub fn save_settings(&self) -> Result<(), String> {
        util::write_json(&self.dir.join("settings.json"), &self.settings)
    }

    fn save_scripts(&self) -> Result<(), String> {
        util::write_json(&self.dir.join("scripts.json"), &json!(self.scripts))
    }

    fn save_games(&self) -> Result<(), String> {
        util::write_json(
            &self.dir.join("games.json"),
            &json!({"favorites": self.favorites, "recents": self.recents}),
        )
    }

    fn script_path(&self, id: &str) -> Result<PathBuf, String> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err("Invalid script id".into());
        }
        Ok(self.dir.join("scripts").join(format!("{id}.luau")))
    }

    fn create(&self, name: &str, source: &str) -> Result<ScriptMeta, String> {
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
        let now = util::now_ms();
        util::write_private_atomic(&self.script_path(&id)?, source.as_bytes())?;
        Ok(ScriptMeta { id, name: clean_name(name), autoexec: false, created: now, updated: now })
    }

    pub fn new_script(&mut self, name: &str, source: &str) -> Result<ScriptMeta, String> {
        let meta = self.create(name, source)?;
        self.scripts.push(meta.clone());
        self.save_scripts()?;
        Ok(meta)
    }

    pub fn read(&self, id: &str) -> Result<String, String> {
        fs::read_to_string(self.script_path(id)?).map_err(|_| "That script is missing".into())
    }

    pub fn save(&mut self, id: &str, source: &str) -> Result<(), String> {
        if source.len() > 1024 * 1024 {
            return Err("Scripts are limited to 1 MiB".into());
        }
        util::write_private_atomic(&self.script_path(id)?, source.as_bytes())?;
        if let Some(meta) = self.scripts.iter_mut().find(|s| s.id == id) {
            meta.updated = util::now_ms();
        }
        self.save_scripts()
    }

    pub fn rename(&mut self, id: &str, name: &str) -> Result<(), String> {
        let meta = self.scripts.iter_mut().find(|s| s.id == id).ok_or("That script is missing")?;
        meta.name = clean_name(name);
        self.save_scripts()
    }

    pub fn set_autoexec(&mut self, id: &str, on: bool) -> Result<(), String> {
        let meta = self.scripts.iter_mut().find(|s| s.id == id).ok_or("That script is missing")?;
        meta.autoexec = on;
        self.save_scripts()
    }

    pub fn delete(&mut self, id: &str) -> Result<(), String> {
        let path = self.script_path(id)?;
        self.scripts.retain(|s| s.id != id);
        let _ = fs::remove_file(path);
        self.save_scripts()
    }

    pub fn autoexec_sources(&self) -> Vec<(String, String)> {
        self.scripts
            .iter()
            .filter(|s| s.autoexec)
            .filter_map(|s| Some((s.name.clone(), self.read(&s.id).ok()?)))
            .collect()
    }

    pub fn toggle_favorite(&mut self, game: GameRef) -> Result<bool, String> {
        let on = if let Some(index) = self.favorites.iter().position(|g| g.place_id == game.place_id) {
            self.favorites.remove(index);
            false
        } else {
            self.favorites.insert(0, game);
            true
        };
        self.save_games()?;
        Ok(on)
    }

    pub fn played(&mut self, mut game: GameRef) -> Result<(), String> {
        game.last_played = util::now_ms();
        self.recents.retain(|g| g.place_id != game.place_id);
        self.recents.insert(0, game);
        self.recents.truncate(24);
        self.save_games()
    }

    pub fn setting_bool(&self, section: &str, key: &str) -> bool {
        self.settings[section][key].as_bool().unwrap_or(false)
    }
}

fn clean_name(name: &str) -> String {
    let name: String = name.trim().chars().filter(|c| !c.is_control()).take(64).collect();
    if name.is_empty() { "untitled".into() } else { name }
}
