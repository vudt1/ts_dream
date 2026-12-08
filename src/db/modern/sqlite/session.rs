//! Session-level adapter for the modern 0001 schema.
//! Shared PK: `accounts.player_id = characters.character_id`.
//!
//! Network/account ids remain in `Session.id`; the normalized database primary
//! key is carried by `Session.db_character_id`.

use crate::db::modern::model::{PetStorageType, StorageType};
use crate::db::pool::DbPool;
use crate::server::session::{HotkeySlot, InventoryItem, PetState, Session};
use sqlx::Row;

pub const DEFAULT_COLOR_HEX: &str = "0000000000000000";
pub const COLOR_HEX_LEN: usize = 16;

/// Normalize an appearance color hex string to 16 uppercase hex characters,
/// falling back to [`DEFAULT_COLOR_HEX`] when empty, wrong length, or non-hex.
pub fn normalize_color_hex(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() == COLOR_HEX_LEN && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        trimmed.to_ascii_uppercase()
    } else {
        DEFAULT_COLOR_HEX.to_string()
    }
}

pub struct SqliteSessionRepository<'a> {
    pub pool: &'a DbPool,
}

impl SqliteSessionRepository<'_> {
    /// Load the character selected by its account id and hydrate the complete
    /// wire-visible session from 0001 tables. `account_id` is the shared PK (`character_id`).
    pub async fn load(&self, account_id: i64, session: &mut Session) -> Result<bool, sqlx::Error> {
        let Some(row) = sqlx::query(
            "SELECT c.playerid AS id, c.name, c.level, c.jobtype AS job, c.gender AS sex, c.hair, c.color, c.element,
                    c.rebornstage AS reborn, c.curhp AS hp, c.maxhp AS hp_max, c.cursp AS sp, c.maxsp AS sp_max,
                    c.freepoints AS stat_point, c.skillpoint AS skill_point, c.baseint AS int_attr,
                    c.baseatk AS atk, c.basedef AS def, c.basehpx AS hpx, basespx AS spx, c.baseagi AS agi,
                    c.equipatk, c.equipdef, c.equipint, c.equipagi, c.equiphpx, c.equipspx,
                    c.reputation,
                    c.mapid AS map_id, c.mapx AS map_x, c.mapy AS map_y,
                    c.pk, c.curexp AS texp,
                    COALESCE(m.gold, 0) AS gold, COALESCE(m.bankgold, 0) AS bank_gold,
                    COALESCE(m.shoppoint, 0) AS shop_point,
                    c.newbie,
                    c.ghost, c.god, c.guild_id,
                    c.savemap_id, c.savemap_x, c.savemap_y
             FROM characters c
             LEFT JOIN character_money m ON m.playerid = c.playerid
             WHERE c.playerid = ?
             LIMIT 1",
        )
        .bind(account_id)
        .fetch_optional(&self.pool.read)
        .await?
        else {
            return Ok(false);
        };

        session.db_character_id = row.get("id");
        session.name = row.get("name");
        session.level = clamp_u8(row.get("level"));
        session.job = clamp_u8(row.get("job"));
        session.sex = clamp_u8(row.get("sex"));
        session.hair = clamp_u16(row.get("hair"));
        session.color = normalize_color_hex(&row.get::<String, _>("color"));
        session.thuoctinh = clamp_u8(row.get("element"));
        session.reborn = clamp_u8(row.get("reborn"));
        session.hp = clamp_u16(row.get("hp"));
        session.hp_max = clamp_u16(row.get("hp_max"));
        session.sp = clamp_u16(row.get("sp"));
        session.sp_max = clamp_u16(row.get("sp_max"));
        session.point = clamp_u16(row.get("stat_point"));
        session.skill_point = clamp_u16(row.get("skill_point"));
        session.int1 = clamp_u16(row.get("int_attr"));
        session.atk = clamp_u16(row.get("atk"));
        session.def = clamp_u16(row.get("def"));
        session.hpx = clamp_u16(row.get("hpx"));
        session.spx = clamp_u16(row.get("spx"));
        session.agi = clamp_u16(row.get("agi"));
        session.atk2 = row.try_get::<i64, _>("equipatk").map(|v| v.max(0) as u32).unwrap_or(0);
        session.def2 = row.try_get::<i64, _>("equipdef").map(|v| v.max(0) as u32).unwrap_or(0);
        session.int2 = row.try_get::<i64, _>("equipint").map(|v| v.max(0) as u32).unwrap_or(0);
        session.agi2 = row.try_get::<i64, _>("equipagi").map(|v| v.max(0) as u32).unwrap_or(0);
        session.hpx2 = row.try_get::<i64, _>("equiphpx").map(|v| v.max(0) as u32).unwrap_or(0);
        session.spx2 = row.try_get::<i64, _>("equipspx").map(|v| v.max(0) as u32).unwrap_or(0);
        session.tiengtam = clamp_u16(row.get("reputation"));
        session.map_id = clamp_u16(row.get("map_id"));
        session.map_x = clamp_u16(row.get("map_x"));
        session.map_y = clamp_u16(row.get("map_y"));
        session.pk = clamp_u8(row.get("pk"));
        session.texp = row.get::<i64, _>("texp") as u32;
        session.gold = row.get::<i64, _>("gold") as u32;
        session.bank_gold = row.get::<i64, _>("bank_gold") as u32;
        session.shop_point = row.get::<i64, _>("shop_point") as u32;
        session.newbie = row.get::<i64, _>("newbie") as u32;
        session.ghost = row.try_get::<i64, _>("ghost").map(clamp_u8).unwrap_or(0);
        session.god = row.try_get::<i64, _>("god").map(|v| v.max(0) as u32).unwrap_or(0);
        session.guild_id = row.try_get::<i64, _>("guild_id").map(|v| v.max(0) as u32).unwrap_or(0);
        session.savemap = clamp_u16(row.get("savemap_id"));
        session.savemap_x = clamp_u16(row.get("savemap_x"));
        session.savemap_y = clamp_u16(row.get("savemap_y"));

        session.homdo = self.load_items(session.db_character_id, StorageType::Bag).await?;
        session.tientrang = self.load_items(session.db_character_id, StorageType::Bank).await?;
        session.tuideo = self.load_items(session.db_character_id, StorageType::Secondary).await?;
        session.trangbi = self.load_items(session.db_character_id, StorageType::Equip).await?;
        session.luulang = self.load_items(session.db_character_id, StorageType::Warehouse).await?;
        session.active_pet_stt = 0;
        session.pets = self
            .load_pets(session.db_character_id, &mut session.active_pet_stt)
            .await?;
        session.skills = sqlx::query(
            "SELECT skillid AS skill_id, level FROM character_skills WHERE playerid = ? ORDER BY skillid",
        )
        .bind(session.db_character_id)
        .fetch_all(&self.pool.read)
        .await?
        .into_iter()
        .map(|r| (clamp_u16(r.get("skill_id")), clamp_u8(r.get("level"))))
        .collect();
        session.hotkeys = [HotkeySlot::empty(); 11];
        for row in
            sqlx::query("SELECT slot, kind, skillid AS skill_id FROM character_hotkeys WHERE playerid = ?")
                .bind(session.db_character_id)
                .fetch_all(&self.pool.read)
                .await?
        {
            let slot = row.get::<i64, _>("slot");
            if (1..=10).contains(&slot) {
                let skill_id = clamp_u16(row.get("skill_id"));
                let mut kind = clamp_u8(row.get("kind"));
                if kind == 0 && skill_id > 0 {
                    kind = 2;
                }
                session.hotkeys[slot as usize] = HotkeySlot {
                    kind,
                    id: skill_id,
                };
            }
        }
        self.load_eve_state(session).await?;
        Ok(true)
    }

    /// Hydrate the Eve/quest-log collections (`quest_tasks`, `quest_dont`,
    /// `bit_flags`, `completed_eve_counts`) from the quest tables.
    async fn load_eve_state(&self, session: &mut Session) -> Result<(), sqlx::Error> {
        let id = session.db_character_id;
        session.quest_tasks.clear();
        session.quest_dont.clear();
        session.bit_flags.clear();
        session.completed_eve_counts.clear();
        if id <= 0 {
            return Ok(());
        }
        for row in sqlx::query(
            "SELECT questid, slot, markstep FROM character_quest_tasks WHERE playerid = ?",
        )
        .bind(id)
        .fetch_all(&self.pool.read)
        .await?
        {
            if let Ok(quest_id) = u16::try_from(row.get::<i64, _>("questid")) {
                session.quest_tasks.insert(
                    quest_id,
                    (clamp_u8(row.get("slot")), clamp_u8(row.get("markstep"))),
                );
            }
        }
        for row in sqlx::query("SELECT mark FROM character_quest_dont WHERE playerid = ?")
            .bind(id)
            .fetch_all(&self.pool.read)
            .await?
        {
            if let Ok(mark) = u16::try_from(row.get::<i64, _>("mark")) {
                session.quest_dont.insert(mark);
            }
        }
        for row in sqlx::query("SELECT flagindex FROM character_bit_flags WHERE playerid = ?")
            .bind(id)
            .fetch_all(&self.pool.read)
            .await?
        {
            if let Ok(flag_index) = u32::try_from(row.get::<i64, _>("flagindex")) {
                session.bit_flags.insert(flag_index);
            }
        }
        for row in sqlx::query(
            "SELECT scene_id, eventid, completioncount FROM character_completed_events WHERE playerid = ?",
        )
        .bind(id)
        .fetch_all(&self.pool.read)
        .await?
        {
            let scene_id = clamp_u16(row.get::<i64, _>("scene_id"));
            session.completed_eve_counts.insert(
                (scene_id, row.get::<i64, _>("eventid") as i32),
                row.get::<i64, _>("completioncount") as i32,
            );
        }
        Ok(())
    }

    pub async fn load_items(
        &self,
        character_id: i64,
        storage: StorageType,
    ) -> Result<Vec<InventoryItem>, sqlx::Error> {
        let sql = format!(
            "SELECT {} FROM inventories WHERE playerid = ? AND storagetype = ? AND itemid > 0 ORDER BY slot",
            crate::db::modern::sqlite::inventories::SELECT_COLUMNS
        );
        let rows = sqlx::query(&sql)
            .bind(character_id)
            .bind(storage.value())
            .fetch_all(&self.pool.read)
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| InventoryItem {
                slot: clamp_u8(r.get("slot")),
                id: clamp_u16(r.get("item_id")),
                count: clamp_u8(r.get("quantity")),
                doben: clamp_u8(r.get("damage")),
                long_val: clamp_u8(r.get("element")),
                giatri_long: clamp_u8(r.get("element_value")),
                khang: clamp_u8(r.get("proof_kind")),
                texp: r.get::<i64, _>("grow_exp") as u32,
                ..Default::default()
            })
            .collect())
    }

    async fn load_pets(
        &self,
        character_id: i64,
        active_pet_stt: &mut u8,
    ) -> Result<Vec<PetState>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT storagetype AS storage_type, slot, petid AS pet_id, name, level, element,
                    rebornstage AS reborn, curhp AS hp, maxhp AS hp_max, cursp AS sp, maxsp AS sp_max,
                    baseint AS int_attr, baseatk AS atk, basedef AS def, basehpx AS hpx, basespx AS spx,
                    baseagi AS agi, fai,
                    thd, texp, skillpoint AS skill_point, quest, isactive,
                    skill1_id, skill1_level, skill2_id, skill2_level,
                    skill3_id, skill3_level, skill4_id, skill4_level
              FROM character_pets WHERE playerid = ? AND petid > 0 ORDER BY storagetype, slot",
        )
        .bind(character_id)
        .fetch_all(&self.pool.read)
        .await?;
        let mut pets = Vec::with_capacity(rows.len());
        for r in rows {
            let storage: u8 = r.get("storage_type");
            let slot = clamp_u8(r.get("slot"));
            let is_active: i64 = r.try_get("isactive").unwrap_or(0);
            if storage == 1 && is_active == 1 {
                *active_pet_stt = slot;
            }
            let storage_type = PetStorageType::from_value(storage).unwrap_or(PetStorageType::Carried);
            pets.push(PetState {
                stt: if storage_type == PetStorageType::Carried {
                    slot
                } else {
                    slot.saturating_add(4)
                },
                storage_type,
                id: clamp_u16(r.get("pet_id")),
                name: r.get("name"),
                level: clamp_u8(r.get("level")),
                thuoctinh: clamp_u8(r.get("element")),
                reborn: clamp_u8(r.get("reborn")),
                hp: clamp_u16(r.get("hp")),
                hp_max: clamp_u16(r.get("hp_max")),
                sp: clamp_u16(r.get("sp")),
                sp_max: clamp_u16(r.get("sp_max")),
                int1: clamp_u16(r.get("int_attr")),
                atk: clamp_u16(r.get("atk")),
                def: clamp_u16(r.get("def")),
                hpx: clamp_u16(r.get("hpx")),
                spx: clamp_u16(r.get("spx")),
                agi: clamp_u16(r.get("agi")),
                fai: clamp_u16(r.get("fai")),
                thd: clamp_u16(r.get("thd")),
                texp: r.get::<i64, _>("texp") as u32,
                skill_point: clamp_u16(r.get("skill_point")),
                quest: clamp_u8(r.get("quest")),
                skills: [
                    (
                        clamp_u16(r.get("skill1_id")),
                        clamp_u8(r.get("skill1_level")),
                    ),
                    (
                        clamp_u16(r.get("skill2_id")),
                        clamp_u8(r.get("skill2_level")),
                    ),
                    (
                        clamp_u16(r.get("skill3_id")),
                        clamp_u8(r.get("skill3_level")),
                    ),
                    (
                        clamp_u16(r.get("skill4_id")),
                        clamp_u8(r.get("skill4_level")),
                    ),
                ],
                ..Default::default()
            });
        }
        Ok(pets)
    }

    /// Save all mutable Session state in one SQLite transaction.
    pub async fn save(&self, session: &Session) -> Result<(), sqlx::Error> {
        if session.db_character_id <= 0 {
            return Ok(());
        }
        let mut tx = self.pool.write.begin().await?;
        self.save_in_tx(&mut tx, session).await?;
        tx.commit().await
    }

    /// Save all mutable Session state inside an existing SQLite transaction
    /// (enables multi-session atomic saves across party members).
    pub async fn save_in_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        session: &Session,
    ) -> Result<(), sqlx::Error> {
        let character_id = session.db_character_id;
        if character_id <= 0 {
            return Ok(());
        }
        sqlx::query(
            "UPDATE characters SET level=?, jobtype=?, gender=?, hair=?, color=?, element=?, rebornstage=?, curhp=?, maxhp=?, cursp=?, maxsp=?,
             freepoints=?, skillpoint=?, baseint=?, baseatk=?, basedef=?, basehpx=?, basespx=?, baseagi=?,
             equipatk=?, equipdef=?, equipint=?, equipagi=?, equiphpx=?, equipspx=?,
             reputation=?, mapid=?, mapx=?, mapy=?,
             pk=?, curexp=?, newbie=?, ghost=?, god=?, guild_id=?, savemap_id=?, savemap_x=?, savemap_y=? WHERE playerid=?",
        )
        .bind(i64::from(session.level)).bind(i64::from(session.job)).bind(i64::from(session.sex)).bind(i64::from(session.hair))
        .bind(normalize_color_hex(&session.color))
        .bind(i64::from(session.thuoctinh)).bind(i64::from(session.reborn)).bind(i64::from(session.hp)).bind(i64::from(session.hp_max))
        .bind(i64::from(session.sp)).bind(i64::from(session.sp_max)).bind(i64::from(session.point)).bind(i64::from(session.skill_point))
        .bind(i64::from(session.int1)).bind(i64::from(session.atk)).bind(i64::from(session.def)).bind(i64::from(session.hpx))
        .bind(i64::from(session.spx)).bind(i64::from(session.agi))
        .bind(i64::from(session.atk2)).bind(i64::from(session.def2)).bind(i64::from(session.int2))
        .bind(i64::from(session.agi2)).bind(i64::from(session.hpx2)).bind(i64::from(session.spx2))
        .bind(i64::from(session.tiengtam)).bind(i64::from(session.map_id)).bind(i64::from(session.map_x))
        .bind(i64::from(session.map_y)).bind(i64::from(session.pk)).bind(i64::from(session.texp)).bind(i64::from(session.newbie))
        .bind(i64::from(session.ghost)).bind(i64::from(session.god)).bind(i64::from(session.guild_id))
        .bind(i64::from(session.savemap)).bind(i64::from(session.savemap_x)).bind(i64::from(session.savemap_y))
        .bind(character_id).execute(&mut **tx).await?;
        sqlx::query("INSERT INTO character_money (playerid, gold, bankgold, shoppoint) VALUES (?, ?, ?, ?) ON CONFLICT(playerid) DO UPDATE SET gold=excluded.gold, bankgold=excluded.bankgold, shoppoint=excluded.shoppoint")
            .bind(character_id).bind(i64::from(session.gold)).bind(i64::from(session.bank_gold)).bind(i64::from(session.shop_point)).execute(&mut **tx).await?;

        sqlx::query("DELETE FROM inventories WHERE playerid = ?")
            .bind(character_id)
            .execute(&mut **tx)
            .await?;
        let insert_inventory_sql = format!(
            "INSERT INTO inventories ({}) VALUES ({})",
            crate::db::modern::sqlite::inventories::INVENTORY_COLUMNS,
            crate::db::modern::sqlite::inventories::inventory_placeholders(23),
        );
        for (storage, items) in session.containers() {
            for item in items.iter().filter(|i| i.id > 0) {
                sqlx::query(&insert_inventory_sql)
                    .bind(character_id)
                    .bind(i64::from(storage.value()))
                    .bind(i64::from(item.slot))
                    .bind(i64::from(item.id))
                    .bind(i64::from(item.count))
                    .bind(i64::from(item.doben))
                    .bind(i64::from(item.long_val))
                    .bind(i64::from(item.giatri_long))
                    .bind(i64::from(item.khang))
                    .bind(0i64) // growlevel
                    .bind(i64::from(item.texp))
                    .bind(0i64) // specialkind
                    .bind(0i64) // stoneattr
                    .bind(0i64) // stonelevel
                    .bind(0i64) // enhancelevel
                    .bind(0.0f64) // deletetime
                    .bind(0i64) // damageditemid
                    .bind(0i64) // islocked
                    .bind(0i64) // reinforced
                    .bind(0i64) // affix1
                    .bind(0i64) // affix2
                    .bind(0i64) // affix3
                    .bind(0i64) // stylelevel
                    .execute(&mut **tx)
                    .await?;
            }
        }
        sqlx::query("DELETE FROM character_pets WHERE playerid = ?")
            .bind(character_id)
            .execute(&mut **tx)
            .await?;
        for pet in session.pets.iter().filter(|p| p.id > 0) {
            let (storage, slot) = crate::db::persist::pet_storage_and_slot(pet);
            let is_active: i64 = if storage == 1 && pet.stt == session.active_pet_stt {
                1
            } else {
                0
            };
            let [s1, s2, s3, s4] = pet.skills;
            sqlx::query("INSERT INTO character_pets (playerid, storagetype, slot, petid, name, level, element, rebornstage, curhp, maxhp, cursp, maxsp, baseint, baseatk, basedef, basehpx, basespx, baseagi, fai, thd, texp, skillpoint, quest, skill1_id, skill1_level, skill2_id, skill2_level, skill3_id, skill3_level, skill4_id, skill4_level, isactive) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
                .bind(character_id).bind(storage).bind(i64::from(slot)).bind(i64::from(pet.id)).bind(&pet.name).bind(i64::from(pet.level)).bind(i64::from(pet.thuoctinh)).bind(i64::from(pet.reborn)).bind(i64::from(pet.hp)).bind(i64::from(pet.hp_max)).bind(i64::from(pet.sp)).bind(i64::from(pet.sp_max)).bind(i64::from(pet.int1)).bind(i64::from(pet.atk)).bind(i64::from(pet.def)).bind(i64::from(pet.hpx)).bind(i64::from(pet.spx)).bind(i64::from(pet.agi)).bind(i64::from(pet.fai)).bind(i64::from(pet.thd)).bind(i64::from(pet.texp)).bind(i64::from(pet.skill_point)).bind(i64::from(pet.quest)).bind(i64::from(s1.0)).bind(i64::from(s1.1)).bind(i64::from(s2.0)).bind(i64::from(s2.1)).bind(i64::from(s3.0)).bind(i64::from(s3.1)).bind(i64::from(s4.0)).bind(i64::from(s4.1)).bind(is_active).execute(&mut **tx).await?;
        }
        sqlx::query("DELETE FROM character_skills WHERE playerid = ?")
            .bind(character_id)
            .execute(&mut **tx)
            .await?;
        for (id, level) in &session.skills {
            sqlx::query("INSERT INTO character_skills (playerid, skillid, level, sp, saveflag) VALUES (?, ?, ?, 0, 0)")
                .bind(character_id).bind(i64::from(*id)).bind(i64::from(*level)).execute(&mut **tx).await?;
        }
        sqlx::query("DELETE FROM character_hotkeys WHERE playerid = ?")
            .bind(character_id)
            .execute(&mut **tx)
            .await?;
        for (slot, entry) in session.hotkeys.iter().enumerate().skip(1) {
            if entry.kind > 0 && entry.id > 0 {
                sqlx::query(
                    "INSERT INTO character_hotkeys (playerid, slot, kind, skillid) VALUES (?, ?, ?, ?)",
                )
                .bind(character_id)
                .bind(slot as i64)
                .bind(i64::from(entry.kind))
                .bind(i64::from(entry.id))
                .execute(&mut **tx)
                .await?;
            }
        }
        self.save_eve_state_tx(tx, session, character_id).await
    }

    /// Persist the Eve/quest-log collections (`quest_tasks`, `quest_dont`,
    /// `bit_flags`, `completed_eve_counts`) inside the caller's main SQLite
    /// transaction so any failure rolls back the entire session save atomically.
    async fn save_eve_state_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        session: &Session,
        character_id: i64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM character_quest_tasks WHERE playerid = ?")
            .bind(character_id)
            .execute(&mut **tx)
            .await?;
        let mut tasks: Vec<(u16, (u8, u8))> = session
            .quest_tasks
            .iter()
            .map(|(&quest_id, &row)| (quest_id, row))
            .collect();
        tasks.sort_unstable();
        for (quest_id, (slot, step)) in tasks {
            sqlx::query(
                "INSERT INTO character_quest_tasks (playerid, questid, slot, markstep) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(character_id)
            .bind(i64::from(quest_id))
            .bind(i64::from(slot))
            .bind(i64::from(step))
            .execute(&mut **tx)
            .await?;
        }

        sqlx::query("DELETE FROM character_quest_dont WHERE playerid = ?")
            .bind(character_id)
            .execute(&mut **tx)
            .await?;
        let mut marks: Vec<u16> = session.quest_dont.iter().copied().collect();
        marks.sort_unstable();
        for mark in marks {
            sqlx::query("INSERT INTO character_quest_dont (playerid, mark) VALUES (?, ?)")
                .bind(character_id)
                .bind(i64::from(mark))
                .execute(&mut **tx)
                .await?;
        }

        let now = chrono::Utc::now().timestamp();

        sqlx::query("DELETE FROM character_bit_flags WHERE playerid = ?")
            .bind(character_id)
            .execute(&mut **tx)
            .await?;
        let mut bit_flags: Vec<u32> = session.bit_flags.iter().copied().collect();
        bit_flags.sort_unstable();
        for flag_index in bit_flags {
            sqlx::query(
                "INSERT INTO character_bit_flags (playerid, flagindex, set_at) VALUES (?, ?, ?)",
            )
            .bind(character_id)
            .bind(i64::from(flag_index))
            .bind(now)
            .execute(&mut **tx)
            .await?;
        }

        if session.completed_eve_counts.is_empty() {
            sqlx::query("DELETE FROM character_completed_events WHERE playerid = ?")
                .bind(character_id)
                .execute(&mut **tx)
                .await?;
        } else {
            let existing_rows = sqlx::query(
                "SELECT scene_id, eventid FROM character_completed_events WHERE playerid = ?",
            )
            .bind(character_id)
            .fetch_all(&mut **tx)
            .await?;
            for row in existing_rows {
                let scene_id = clamp_u16(row.get::<i64, _>("scene_id"));
                let event_id = row.get::<i64, _>("eventid") as i32;
                if !session.completed_eve_counts.contains_key(&(scene_id, event_id)) {
                    sqlx::query(
                        "DELETE FROM character_completed_events \
                         WHERE playerid = ? AND scene_id = ? AND eventid = ?",
                    )
                    .bind(character_id)
                    .bind(i64::from(scene_id))
                    .bind(i64::from(event_id))
                    .execute(&mut **tx)
                    .await?;
                }
            }
            let mut counts: Vec<((u16, i32), i32)> = session
                .completed_eve_counts
                .iter()
                .map(|(&key, &count)| (key, count))
                .collect();
            counts.sort_unstable();
            for ((scene_id, event_id), count) in counts {
                // First completion stamps `completedat`; later ones only bump the
                // counter, keeping the original timestamp meaningful.
                sqlx::query(
                    "INSERT INTO character_completed_events \
                     (playerid, scene_id, eventid, completedat, completioncount) VALUES (?, ?, ?, ?, ?) \
                     ON CONFLICT(playerid, scene_id, eventid) DO UPDATE SET \
                     completioncount = excluded.completioncount",
                )
                .bind(character_id)
                .bind(i64::from(scene_id))
                .bind(i64::from(event_id))
                .bind(now)
                .bind(i64::from(count))
                .execute(&mut **tx)
                .await?;
            }
        }

        Ok(())
    }

    /// Create a character and seed its starter state in **one atomic
    /// transaction** (E3): the full `characters` row (stats from the aLogin
    /// packet; `hair` covers style/hair/face/color per the 0001 schema), the
    /// `character_money` ledger, the `accounts` password overwrite (non-empty
    /// `pass1`/`pass2` from the packet replace the dashboard passwords), and the
    /// starter `inventories` rows — all commit or roll back together. A crash
    /// between the old two-transaction steps can no longer leave a half-created
    /// row. UNIQUE(name) violation rolls back the whole batch so the handler can
    /// toast `09 03 01`.
    ///
    /// `session` must already reflect the new character (via
    /// `apply_to_session`); on success `session.db_character_id` is set.
    /// The 8-byte appearance color (`session.color`) is persisted as 16
    /// uppercase hex characters in `characters.color`, separate from `hair`.
    pub async fn create_and_seed(
        &self,
        account_id: i64,
        name: &[u8],
        seed: &crate::db::modern::traits::CharacterSeed,
        session: &mut Session,
        pass1: &[u8],
        pass2: &[u8],
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.write.begin().await?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        // 1. Full character row (mirrors `save()` columns so the row is never
        //    half-initialised, even if the process dies right after commit).
        sqlx::query(
            "INSERT INTO characters (playerid, name, level, gender, hair, color, element,
             rebornstage, curhp, maxhp, cursp, maxsp, curexp, nextexp, freepoints, skillpoint,
             baseint, baseatk, basedef, basehpx, basespx, baseagi,
             equipatk, equipdef, equipint, equipagi, equiphpx, equipspx,
             reputation, pk, mapid, mapx, mapy, jobtype, newbie, ghost, god, guild_id,
             savemap_id, savemap_x, savemap_y)
             VALUES (?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?, 0, 0, 0, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, 0, 0, ?, ?, ?, ?, ?, ?)",
        )
        .bind(account_id).bind(name)
        .bind(seed.level).bind(seed.sex).bind(seed.hair)
        .bind(normalize_color_hex(&session.color))
        .bind(seed.element)
        .bind(i64::from(session.hp)).bind(i64::from(session.hp_max))
        .bind(i64::from(session.sp)).bind(i64::from(session.sp_max))
        .bind(i64::from(session.texp))
        .bind(i64::from(session.int1)).bind(i64::from(session.atk)).bind(i64::from(session.def))
        .bind(i64::from(session.hpx)).bind(i64::from(session.spx)).bind(i64::from(session.agi))
        .bind(i64::from(session.atk2)).bind(i64::from(session.def2)).bind(i64::from(session.int2))
        .bind(i64::from(session.agi2)).bind(i64::from(session.hpx2)).bind(i64::from(session.spx2))
        .bind(i64::from(session.tiengtam))
        .bind(i64::from(session.map_id)).bind(i64::from(session.map_x)).bind(i64::from(session.map_y))
        .bind(i64::from(session.ghost)).bind(i64::from(session.god)).bind(i64::from(session.guild_id))
        .bind(i64::from(session.savemap)).bind(i64::from(session.savemap_x)).bind(i64::from(session.savemap_y))
        .execute(&mut *tx).await?;
        // 2. Money ledger.
        sqlx::query("INSERT INTO character_money (playerid, gold, bankgold, shoppoint) VALUES (?, ?, ?, ?)")
            .bind(account_id)
            .bind(i64::from(session.gold))
            .bind(i64::from(session.bank_gold))
            .bind(i64::from(session.shop_point))
            .execute(&mut *tx).await?;
        // 3. Password overwrite. Empty passwords are skipped so a
        //    password-less packet never wipes the dashboard credentials.
        //    BLOB-bound: VISCII-safe, no UTF-8 transcode.
        if !pass1.is_empty() {
            sqlx::query("UPDATE accounts SET pass1 = ?, updatedat = ? WHERE playerid = ?")
                .bind(pass1)
                .bind(now_ms)
                .bind(account_id)
                .execute(&mut *tx)
                .await?;
        }
        if !pass2.is_empty() {
            sqlx::query("UPDATE accounts SET pass2 = ?, updatedat = ? WHERE playerid = ?")
                .bind(pass2)
                .bind(now_ms)
                .bind(account_id)
                .execute(&mut *tx)
                .await?;
        }
        // 4. Starter inventories (type 1 Homdo/bag: 32012×4 slot 1;
        //    type 8 Trangbi: 19737 slot 2) — taken from `session`,
        //    committed in the same Tx.
        let insert_inventory_sql = format!(
            "INSERT INTO inventories ({}) VALUES ({})",
            crate::db::modern::sqlite::inventories::INVENTORY_COLUMNS,
            crate::db::modern::sqlite::inventories::inventory_placeholders(23),
        );
        for (storage, items) in session.containers() {
            for item in items.iter().filter(|i| i.id > 0) {
                sqlx::query(&insert_inventory_sql)
                    .bind(account_id)
                    .bind(i64::from(storage.value()))
                    .bind(i64::from(item.slot))
                    .bind(i64::from(item.id))
                    .bind(i64::from(item.count))
                    .bind(i64::from(item.doben))
                    .bind(i64::from(item.long_val))
                    .bind(i64::from(item.giatri_long))
                    .bind(i64::from(item.khang))
                    .bind(0i64) // growlevel
                    .bind(i64::from(item.texp))
                    .bind(0i64) // specialkind
                    .bind(0i64) // stoneattr
                    .bind(0i64) // stonelevel
                    .bind(0i64) // enhancelevel
                    .bind(0.0f64) // deletetime
                    .bind(0i64) // damageditemid
                    .bind(0i64) // islocked
                    .bind(0i64) // reinforced
                    .bind(0i64) // affix1
                    .bind(0i64) // affix2
                    .bind(0i64) // affix3
                    .bind(0i64) // stylelevel
                    .execute(&mut *tx)
                    .await?;
            }
        }
        let mut marks: Vec<u16> = session.quest_dont.iter().copied().collect();
        marks.sort_unstable();
        for mark in marks {
            sqlx::query("INSERT OR IGNORE INTO character_quest_dont (playerid, mark) VALUES (?, ?)")
                .bind(account_id)
                .bind(i64::from(mark))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        session.db_character_id = account_id;
        Ok(())
    }
}

fn clamp_u8(v: i64) -> u8 {
    v.clamp(0, i64::from(u8::MAX)) as u8
}
fn clamp_u16(v: i64) -> u16 {
    v.clamp(0, i64::from(u16::MAX)) as u16
}
