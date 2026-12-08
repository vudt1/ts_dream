//! Inventory base (Op 0x17 subs 2, 3, 10, 11, 12) & Use items (Op 0x17 sub 15)
//! & Reborn (sub 46). Live-server path persists homdo/trangbi mutations through
//! `persist`; golden replay keeps everything in-memory over the seeded session.

use crate::db::persist;
use crate::db::pool::DbPool;
use crate::protocol::{
    encoder, ITEM_SUB_EQUIP, ITEM_SUB_MOVE_STACK, ITEM_SUB_PET_EQUIP, ITEM_SUB_PET_UNEQUIP,
    ITEM_SUB_SORT, ITEM_SUB_UNEQUIP,
};
use crate::server::dispatcher::{hex_of, HandleOutcome, OpcodeCtx};
use crate::server::handlers::stats::build_stat_update;
use crate::server::inventory::{HOMDO_SLOTS, STACK_CAP};
use crate::server::map_drops;
use crate::server::session::{pet_equip_slot, registry_update_if_online, Conn, InventoryItem};
use crate::server::spawn::sys_msg_frame;
use std::sync::Arc;

fn reject_if_in_battle(conn: &Conn, out: &mut HandleOutcome) -> bool {
    if conn.session.battle_id > 0 {
        out.send(sys_msg_frame(
            "Không thể thay đổi trang bị khi đang trong trận đấu!",
        ));
        return true;
    }
    false
}

/// Pickup range (`-150 <= dx <= 150`, same for dy).
const PICKUP_RANGE: i32 = 150;

/// Dispatch Opcode 0x17 — Inventory operations (Level-2 subcode routing).
///
/// The whole 0x17 family funnels here from the Level-1 dispatcher: base bag
/// ops below, plus the player-shop (30..=33), storage-transfer (51|52), and
/// reborn branches that used to sit inline in the dispatcher.
pub async fn handle_inventory(ctx: &mut OpcodeCtx<'_>) {
    if (30..=33).contains(&ctx.sub) {
        crate::server::handlers::shops::handle_player_shop(ctx).await;
        return;
    }
    if matches!(ctx.sub, 51 | 52) {
        crate::server::handlers::trade_storage::handle_storage_transfer(ctx).await;
        return;
    }
    if ctx.sub == 0x6E {
        crate::server::handlers::arena::handle_arena(ctx).await;
        return;
    }
    let conn = &mut ctx.conn;
    let out = &mut ctx.out;
    let pool = ctx.env.pool;
    let hub = ctx.env.hub;
    let (sub, payload) = (ctx.sub, ctx.payload);
    let decoded = ctx.decoded;
    match sub {
        // Sub 2: Pick up map drop
        2 => handle_pickup(conn, payload, out, pool, hub).await,
        // Sub 3: Drop item
        3 => handle_drop(conn, payload, out, pool, hub).await,
        // Sub 10: Move / stack / split item
        ITEM_SUB_MOVE_STACK => handle_move_stack(conn, payload, decoded, out, pool).await,
        // Sub 11: Equip player item
        ITEM_SUB_EQUIP => handle_equip(conn, payload, out, pool, hub).await,
        // Sub 12: Unequip player item
        ITEM_SUB_UNEQUIP => handle_unequip(conn, payload, out, pool, hub).await,
        // Sub 14: Craft item
        14 => handle_craft(conn, payload, out).await,
        // Sub 15: Use item
        15 => handle_use_item(conn, payload, out, pool, ctx.data).await,
        // Sub 17: Equip pet item
        ITEM_SUB_PET_EQUIP => handle_pet_equip(conn, payload, out, pool).await,
        // Sub 18: Unequip pet item
        ITEM_SUB_PET_UNEQUIP => handle_pet_unequip(conn, payload, out, pool).await,
        // Sub 20: Battle item/skill
        20 => handle_battle_item(conn, payload, out).await,
        // Sub 36: Auxiliary bag (Tuideo) query
        36 => handle_auxiliary_bag(conn, payload, out).await,
        // Sub 37: Auxiliary bag move
        37 => handle_auxiliary_bag_move(conn, payload, out).await,
        // Sub 39 (0x39): Compound / Mix items
        0x39 => crate::server::handlers::crafting::handle_compound(ctx).await,
        // Sub 3A (0x3A): Feather socketing into equipment
        0x3A => crate::server::handlers::crafting::handle_socket_feather(ctx).await,
        // Sub 3C (0x3C): Sort homdo bag
        ITEM_SUB_SORT => handle_sort_homdo(conn, out, pool).await,
        // Sub 45: Warp item
        45 => handle_warp_jail(conn, payload, out).await,
        // Sub 46: Player reborn
        46 => handle_reborn(conn, payload, out, ctx.data, pool).await,
        _ => {}
    }
}

async fn handle_pickup(
    conn: &mut Conn,
    payload: &[u8],
    out: &mut HandleOutcome,
    pool: Option<&crate::db::pool::DbPool>,
    hub: Option<&crate::web::server_control::ServerControl>,
) {
    if conn.session.battle_id > 0 || payload.is_empty() {
        return;
    }
    let map_id = conn.session.map_id;
    let slot = payload[0];
    let Some(drop) = map_drops::get(map_id, slot) else {
        // Nothing on that map slot — client-verified toast (opcode_17.md §4:
        // `[17][19]` shows "Vật phẩm này tạm thời không thể nhặt lên").
        out.send(crate::server::spawn::ITEM_PICKUP_FAIL);
        return;
    };
    // Distance gate: within ±150 map units of the player.
    let dx = i32::from(drop.map_x) - i32::from(conn.session.map_x);
    let dy = i32::from(drop.map_y) - i32::from(conn.session.map_y);
    if !(-PICKUP_RANGE..=PICKUP_RANGE).contains(&dx)
        || !(-PICKUP_RANGE..=PICKUP_RANGE).contains(&dy)
    {
        out.send(crate::server::spawn::ITEM_PICKUP_FAIL);
        return; // out of range: the drop stays on the map
    }
    // A full bag must leave the drop untouched and reply with the pickup-fail
    // toast — probe on a copy first.
    let mut probe = conn.session.homdo.clone();
    if crate::server::inventory::add_item(&mut probe, drop.item.clone()).is_empty() {
        out.send(crate::server::spawn::ITEM_PICKUP_FAIL);
        return;
    }
    let Some(drop) = map_drops::take(map_id, slot) else {
        return;
    };
    let affected = conn.session.add_homdo_item(drop.item.clone());
    // Persist every slot the (possibly straddling) add touched so the merge
    // increment into an existing stack is not lost on reload.
    for hslot in &affected {
        if let Some(added) = conn.session.homdo.iter().find(|i| i.slot == *hslot) {
            persist::upsert_item(pool, conn.session.id, "homdo", added).await;
        }
    }
    {
        // Pickup acks: 1702 (2-byte LE slot) + 1706 to the picker,
        // and a `04001702` removal broadcast to the map. No dump is emitted.
        out.send(format!("F44405001702{}01", encoder::le16(u16::from(slot))));
        out.send(crate::server::inventory::item_added_frame(&drop.item));
        if let Some(hub) = hub {
            hub.broadcast_except(
                conn.session.id,
                &format!("F44404001702{}", encoder::le16(u16::from(slot))),
            )
            .await;
        }
    }
}

async fn handle_drop(
    conn: &mut Conn,
    payload: &[u8],
    out: &mut HandleOutcome,
    pool: Option<&crate::db::pool::DbPool>,
    hub: Option<&crate::web::server_control::ServerControl>,
) {
    if conn.session.battle_id > 0 || payload.len() < 2 {
        return;
    }
    let hdslot = payload[0];
    let count = payload[1] as u16;
    let Some(pos) = conn.session.homdo.iter().position(|i| i.slot == hdslot) else {
        return;
    };
    let item = conn.session.homdo[pos].clone();
    if item.id == 0 || item.count == 0 || count == 0 || u16::from(item.count) < count {
        return; // need count2 >= requested && count2 > 0
    }
    let map_id = conn.session.map_id;
    let x = conn.session.map_x;
    let y = conn.session.map_y;
    // The drop is placed under a per-map allocated slot (1..=255), NOT the homdo
    // slot, so two players can drop onto the same map without colliding. The
    // client correlates it by (x,y) and echoes that slot back on the pickup.
    // On a full map we refuse silently: the item stays in the bag.
    let mut dropped = item.clone();
    dropped.count = count.min(255) as u8;
    // The map slot is deliberately unused here: the client correlates the drop
    // by (x,y), not by the slot number (the wire carries no slot).
    let Some(_drop_slot) = map_drops::allocate(map_id, dropped.clone(), x, y) else {
        return;
    };

    let rem = item.count - dropped.count;
    if rem > 0 {
        conn.session.homdo[pos].count = rem;
    } else {
        conn.session.homdo.remove(pos);
    }
    registry_update_if_online(&conn.session);
    // Self acks 1703 (drop at x,y) + 1709 (slot, deducted) + 1705 (dump_homdo);
    // map peers see the 1703-only variant.
    out.send(format!(
        "F44409001703{}{}{}01",
        encoder::le16(item.id),
        encoder::le16(x),
        encoder::le16(y)
    ));
    out.send(crate::server::inventory::item_count_changed_frame(
        hdslot,
        dropped.count,
    ));
    out.send(conn.session.dump_homdo());
    if let Some(hub) = hub {
        let frame = format!(
            "F44408001703{}{}{}",
            encoder::le16(item.id),
            encoder::le16(x),
            encoder::le16(y)
        );
        hub.broadcast_except(conn.session.id, &frame).await;
    }
    // Persist either the reduced count or the cleared slot.
    match conn.session.homdo.iter().find(|i| i.slot == hdslot) {
        Some(kept) => persist::upsert_item(pool, conn.session.id, "homdo", kept).await,
        None => {
            let empty = InventoryItem {
                slot: hdslot,
                ..Default::default()
            };
            persist::upsert_item(pool, conn.session.id, "homdo", &empty).await;
        }
    }
}

fn same_stack_attrs(a: &InventoryItem, b: &InventoryItem) -> bool {
    a.id == b.id
        && a.doben == b.doben
        && a.long_val == b.long_val
        && a.giatri_long == b.giatri_long
        && a.khang == b.khang
        && a.texp == b.texp
}

async fn handle_move_stack(
    conn: &mut Conn,
    payload: &[u8],
    decoded: &[u8],
    out: &mut HandleOutcome,
    pool: Option<&DbPool>,
) {
    // Move/stack/split: payload[0]=old slot, [1]=count, [2]=new slot.
    if payload.len() < 3 || reject_if_in_battle(conn, out) {
        return;
    }
    let oldslot = payload[0];
    let count = u16::from(payload[1]);
    let newslot = payload[2];
    let Some(src_idx) = conn.session.homdo.iter().position(|i| i.slot == oldslot) else {
        return;
    };
    let src = conn.session.homdo[src_idx].clone();
    if src.id == 0 || src.count == 0 {
        return;
    }
    let src_count = u16::from(src.count);
    if count == 0 || count > src_count || oldslot == newslot || !(1..=HOMDO_SLOTS).contains(&newslot) {
        return;
    }
    let dst_idx = conn.session.homdo.iter().position(|i| i.slot == newslot);
    if (1..=6).contains(&src.effective_equip_pos()) {
        // Equipment: only moves full item to an empty slot or swaps with dst.
        if count != src_count {
            return;
        }
        if dst_idx.is_none() {
            conn.session.homdo[src_idx].slot = newslot;
            let moved = conn.session.homdo[src_idx].clone();
            let empty = InventoryItem {
                slot: oldslot,
                ..Default::default()
            };
            persist::upsert_item(pool, conn.session.id, "homdo", &empty).await;
            persist::upsert_item(pool, conn.session.id, "homdo", &moved).await;
            registry_update_if_online(&conn.session);
            out.send(hex_of(decoded));
            out.send(conn.session.dump_homdo());
        } else if let Some(d_idx) = dst_idx {
            conn.session.homdo[src_idx].slot = newslot;
            conn.session.homdo[d_idx].slot = oldslot;
            conn.session.homdo.swap(src_idx, d_idx);
            let a = conn.session.homdo[src_idx].clone();
            let b = conn.session.homdo[d_idx].clone();
            persist::upsert_item(pool, conn.session.id, "homdo", &a).await;
            persist::upsert_item(pool, conn.session.id, "homdo", &b).await;
            registry_update_if_online(&conn.session);
            out.send(hex_of(decoded));
            out.send(conn.session.dump_homdo());
        }
        return;
    }
    // Stackable: dst empty (full move or partial split), same attrs merge, or full swap.
    let dst = dst_idx.map(|i| conn.session.homdo[i].clone());
    match dst {
        None => {
            if count < src_count {
                conn.session.homdo[src_idx].count = (src_count - count) as u8;
                let remaining = conn.session.homdo[src_idx].clone();
                let mut split = src;
                split.slot = newslot;
                split.count = count as u8;
                conn.session.homdo.push(split.clone());
                persist::upsert_item(pool, conn.session.id, "homdo", &remaining).await;
                persist::upsert_item(pool, conn.session.id, "homdo", &split).await;
            } else {
                conn.session.homdo[src_idx].slot = newslot;
                let moved = conn.session.homdo[src_idx].clone();
                let empty = InventoryItem {
                    slot: oldslot,
                    ..Default::default()
                };
                persist::upsert_item(pool, conn.session.id, "homdo", &empty).await;
                persist::upsert_item(pool, conn.session.id, "homdo", &moved).await;
            }
            registry_update_if_online(&conn.session);
            out.send(hex_of(decoded));
            out.send(conn.session.dump_homdo());
        }
        Some(d) => {
            let dst_count = u16::from(d.count);
            if same_stack_attrs(&d, &src) && dst_count < STACK_CAP && count + dst_count <= STACK_CAP {
                let d_idx = dst_idx.unwrap();
                if count == src_count {
                    // Full merge: dst absorbs src entirely; oldslot is emptied.
                    conn.session.homdo[d_idx].count = (dst_count + count) as u8;
                    let merged_dst = conn.session.homdo[d_idx].clone();
                    conn.session.homdo.remove(src_idx);
                    let empty = InventoryItem {
                        slot: oldslot,
                        ..Default::default()
                    };
                    persist::upsert_item(pool, conn.session.id, "homdo", &empty).await;
                    persist::upsert_item(pool, conn.session.id, "homdo", &merged_dst).await;
                } else {
                    // Partial merge / split into existing stack
                    conn.session.homdo[src_idx].count = (src_count - count) as u8;
                    conn.session.homdo[d_idx].count = (count + dst_count) as u8;
                    let a = conn.session.homdo[src_idx].clone();
                    let b = conn.session.homdo[d_idx].clone();
                    persist::upsert_item(pool, conn.session.id, "homdo", &a).await;
                    persist::upsert_item(pool, conn.session.id, "homdo", &b).await;
                }
                registry_update_if_online(&conn.session);
                out.send(hex_of(decoded));
                out.send(conn.session.dump_homdo());
            } else if count == src_count {
                // Swap the two slots
                let d_idx = dst_idx.unwrap();
                conn.session.homdo[src_idx].slot = newslot;
                conn.session.homdo[d_idx].slot = oldslot;
                conn.session.homdo.swap(src_idx, d_idx);
                let a = conn.session.homdo[src_idx].clone();
                let b = conn.session.homdo[d_idx].clone();
                persist::upsert_item(pool, conn.session.id, "homdo", &a).await;
                persist::upsert_item(pool, conn.session.id, "homdo", &b).await;
                registry_update_if_online(&conn.session);
                out.send(hex_of(decoded));
                out.send(conn.session.dump_homdo());
            }
        }
    }
}

async fn handle_sort_homdo(
    conn: &mut Conn,
    out: &mut HandleOutcome,
    pool: Option<&DbPool>,
) {
    if reject_if_in_battle(conn, out) {
        return;
    }
    if conn.session.trade.active {
        out.send(sys_msg_frame("Không thể sắp xếp túi đồ khi đang giao dịch!"));
        return;
    }

    let mut result: Vec<InventoryItem> = Vec::with_capacity(conn.session.homdo.len());
    for item in conn.session.homdo.iter().filter(|i| i.id > 0 && i.count > 0) {
        if (1..=6).contains(&item.effective_equip_pos()) || u16::from(item.count) > STACK_CAP {
            result.push(item.clone());
            continue;
        }
        let mut rem = item.count;
        for existing in result.iter_mut() {
            if existing.effective_equip_pos() == 0
                && u16::from(existing.count) < STACK_CAP
                && same_stack_attrs(existing, item)
            {
                let room = (STACK_CAP - u16::from(existing.count)).min(u16::from(rem));
                existing.count += room as u8;
                rem -= room as u8;
                if rem == 0 {
                    break;
                }
            }
        }
        if rem > 0 {
            let mut rest = item.clone();
            rest.count = rem;
            result.push(rest);
        }
    }

    result.sort_by_key(|item| (item.id, std::cmp::Reverse(item.count), item.slot));
    if result.len() > usize::from(HOMDO_SLOTS) {
        out.send(sys_msg_frame("Túi đồ vượt quá giới hạn ô!"));
        return;
    }
    for (idx, item) in result.iter_mut().enumerate() {
        item.slot = (idx + 1) as u8;
    }

    let before_homdo = conn.session.homdo.clone();
    conn.session.homdo = result;
    if !persist::persist_sessions_transaction(pool, &[&conn.session], &["homdo"]).await {
        conn.session.homdo = before_homdo;
        out.send(sys_msg_frame("Lỗi lưu dữ liệu túi đồ!"));
        return;
    }
    registry_update_if_online(&conn.session);
    out.send(conn.session.dump_homdo());
}

async fn handle_equip(
    conn: &mut Conn,
    payload: &[u8],
    out: &mut HandleOutcome,
    pool: Option<&crate::db::pool::DbPool>,
    hub: Option<&crate::web::server_control::ServerControl>,
) {
    if payload.is_empty() || reject_if_in_battle(conn, out) {
        return;
    }
    let homdo_slot = payload[0];
    let Some(pos) = conn.session.homdo.iter().position(|i| i.slot == homdo_slot) else {
        out.send(sys_msg_frame("Không tìm thấy vật phẩm!"));
        return;
    };
    let item = conn.session.homdo[pos].clone();
    let equip_pos = item.effective_equip_pos();
    // Equip gates: id > 0, equip_pos 1..=6, and player level >= item level.
    if item.id == 0 || !(1..=6).contains(&equip_pos) {
        out.send(sys_msg_frame("Vật phẩm này không thể trang bị!"));
        return;
    }
    if conn.session.level < item.lv {
        out.send(sys_msg_frame("Cấp độ chưa đủ để trang bị vật phẩm này!"));
        return;
    }

    conn.session.homdo.remove(pos);
    // Unequip the current occupant of that equip slot into homdo.
    if let Some(old_pos) = conn.session.trangbi.iter().position(|i| i.slot == equip_pos) {
        let mut old_item = conn.session.trangbi.remove(old_pos);
        old_item.slot = homdo_slot;
        persist::upsert_item(pool, conn.session.id, "homdo", &old_item).await;
        conn.session.homdo.push(old_item);
    } else {
        let empty_homdo = InventoryItem {
            slot: homdo_slot,
            ..Default::default()
        };
        persist::upsert_item(pool, conn.session.id, "homdo", &empty_homdo).await;
    }

    let mut equipped = item;
    equipped.slot = equip_pos;
    conn.session.trangbi.push(equipped.clone());
    persist::upsert_item(pool, conn.session.id, "trangbi", &equipped).await;

    out.send(format!("F44403001711{:02X}", homdo_slot));
    conn.session.recompute_stats();
    registry_update_if_online(&conn.session);
    out.send(conn.session.dump_trangbi());
    // Status burst: HP/SP max + gear 2-stats.
    out.send(build_stat_update(0x19, conn.session.hp_max as i32));
    out.send(build_stat_update(0x1A, conn.session.sp_max as i32));
    out.send(build_stat_update(0xCF, conn.session.hpx2 as i32));
    out.send(build_stat_update(0xD0, conn.session.spx2 as i32));
    out.send(build_stat_update(0xD2, conn.session.atk2 as i32));
    out.send(build_stat_update(0xD3, conn.session.def2 as i32));
    out.send(build_stat_update(0xD4, conn.session.int2 as i32));
    out.send(build_stat_update(0xD6, conn.session.agi2 as i32));
    if let Some(hub) = hub {
        // Equip broadcast: `F44408000502` + id + item.
        hub.broadcast_except(
            conn.session.id,
            &format!(
                "{}0502{}{}",
                "F4440800",
                encoder::le32(conn.session.id),
                encoder::le16(equipped.id)
            ),
        )
        .await;
    }
}

async fn handle_unequip(
    conn: &mut Conn,
    payload: &[u8],
    out: &mut HandleOutcome,
    pool: Option<&crate::db::pool::DbPool>,
    hub: Option<&crate::web::server_control::ServerControl>,
) {
    if payload.len() < 2 || reject_if_in_battle(conn, out) {
        return;
    }
    let trangbi_slot = payload[0];
    let homdo_slot = payload[1];
    // Unequip gate: the target homdo slot must be empty.
    if conn
        .session
        .homdo
        .iter()
        .any(|i| i.slot == homdo_slot && i.id > 0)
    {
        out.send(sys_msg_frame("Ô túi đồ đích đã có vật phẩm!"));
        return;
    }
    let Some(pos) = conn
        .session
        .trangbi
        .iter()
        .position(|i| i.slot == trangbi_slot)
    else {
        out.send(sys_msg_frame("Không tìm thấy trang bị!"));
        return;
    };
    let mut item = conn.session.trangbi.remove(pos);
    item.slot = homdo_slot;
    conn.session.homdo.push(item.clone());
    let empty = InventoryItem {
        slot: trangbi_slot,
        ..Default::default()
    };
    persist::upsert_item(pool, conn.session.id, "trangbi", &empty).await;
    persist::upsert_item(pool, conn.session.id, "homdo", &item).await;

    out.send(format!(
        "F44404001710{:02X}{:02X}",
        trangbi_slot, homdo_slot
    ));
    conn.session.recompute_stats();
    registry_update_if_online(&conn.session);
    out.send(conn.session.dump_trangbi());
    out.send(conn.session.dump_homdo());
    out.send(build_stat_update(0x19, conn.session.hp_max as i32));
    out.send(build_stat_update(0x1A, conn.session.sp_max as i32));
    out.send(build_stat_update(0xCF, conn.session.hpx2 as i32));
    out.send(build_stat_update(0xD0, conn.session.spx2 as i32));
    out.send(build_stat_update(0xD2, conn.session.atk2 as i32));
    out.send(build_stat_update(0xD3, conn.session.def2 as i32));
    out.send(build_stat_update(0xD4, conn.session.int2 as i32));
    out.send(build_stat_update(0xD6, conn.session.agi2 as i32));
    if let Some(hub) = hub {
        // Unequip broadcast: `F44408000501` + id + item.
        hub.broadcast_except(
            conn.session.id,
            &format!(
                "F44408000501{}{}",
                encoder::le32(conn.session.id),
                encoder::le16(item.id)
            ),
        )
        .await;
    }
}

async fn handle_use_item(
    conn: &mut Conn,
    payload: &[u8],
    out: &mut HandleOutcome,
    pool: Option<&crate::db::pool::DbPool>,
    data: &crate::data::loader::GameData,
) {
    super::use_item::use_item(conn, payload, out, pool, data).await;
}

pub fn is_reborn_special_skill(id: u16) -> bool {
    matches!(id, 10016..=10019 | 11016..=11019 | 12016..=12019 | 13015..=13018)
}

async fn handle_reborn(
    conn: &mut Conn,
    payload: &[u8],
    out: &mut HandleOutcome,
    data: &crate::data::loader::GameData,
    pool: Option<&crate::db::pool::DbPool>,
) {
    // Requires no equipment in trangbi slots 1..6
    if conn
        .session
        .trangbi
        .iter()
        .any(|i| (1..=6).contains(&i.slot) && i.id > 0)
    {
        let npc_id = encoder::le16(conn.session.idtalking as u16);
        out.send(format!("F44411001401000000010103{}00000000002451", npc_id));
        conn.session.select_menu = 40;
        return;
    }

    if !payload.is_empty() {
        conn.session.hair = u16::from(payload[0]);
    }
    if payload.len() >= 9 {
        let col1 = encoder::u32_le(payload[1], payload[2], payload[3], payload[4]);
        let col2 = encoder::u32_le(payload[5], payload[6], payload[7], payload[8]);
        conn.session.color = format!("{}{}", encoder::le32(col1), encoder::le32(col2));
    }

    let (point_base, skill_point_base, new_reborn, new_job) = if conn.session.reborn == 0 {
        (0u32, 24u32, 1u8, conn.session.job)
    } else {
        let job = if conn.session.select_menu >= 30 {
            (conn.session.select_menu - 30 + 1) as u8
        } else {
            conn.session.job.max(1)
        };
        (24u32, 118u32, 2u8, job)
    };

    let extra_levels = (u32::from(conn.session.level).saturating_sub(120)) / 5;
    conn.session.level = 1;
    conn.session.reborn = new_reborn;
    conn.session.job = new_job;
    conn.session.point = (point_base + extra_levels) as u16;
    conn.session.skill_point = (skill_point_base + extra_levels) as u16;
    conn.session.hp_max = 181;
    conn.session.hp = 181;
    conn.session.sp_max = 181;
    conn.session.sp = 181;
    conn.session.int1 = 0;
    conn.session.atk = 0;
    conn.session.def = 0;
    conn.session.hpx = 0;
    conn.session.spx = 0;
    conn.session.agi = 0;
    conn.session.texp = 13;

    // Retain only special reborn/passive skills
    conn.session
        .skills
        .retain(|(id, _)| is_reborn_special_skill(*id));

    conn.session.recompute_stats();

    persist::update_player(pool, conn.session.id, "Lv", 1).await;
    persist::update_player(
        pool,
        conn.session.id,
        "Point",
        i64::from(conn.session.point),
    )
    .await;
    persist::update_player(
        pool,
        conn.session.id,
        "SkillPoint",
        i64::from(conn.session.skill_point),
    )
    .await;
    persist::update_player(pool, conn.session.id, "Hp", 181).await;
    persist::update_player(pool, conn.session.id, "HpMax", 181).await;
    persist::update_player(pool, conn.session.id, "Sp", 181).await;
    persist::update_player(pool, conn.session.id, "SpMax", 181).await;
    persist::update_player(pool, conn.session.id, "Int", 0).await;
    persist::update_player(pool, conn.session.id, "Atk", 0).await;
    persist::update_player(pool, conn.session.id, "Def", 0).await;
    persist::update_player(pool, conn.session.id, "Hpx", 0).await;
    persist::update_player(pool, conn.session.id, "Spx", 0).await;
    persist::update_player(pool, conn.session.id, "Agi", 0).await;
    if let Some(p) = pool {
        persist::update_player_text(
            &p.write,
            i64::from(conn.session.id),
            "color",
            &conn.session.color,
        )
        .await;
    }
    persist::delete_reborn_skills(pool, conn.session.id).await;

    out.send("F44402002C01");

    // Reborn tail: replay the current talk's OnWin,
    // bump quest step 59411 to 2, send the reborn dialog packet, then the
    // character "dies" (socket closed).
    let idtalking = conn.session.idtalking;
    if idtalking > 0 {
        let mut frames = Vec::new();
        let mut member =
            |_mem: i64| -> Option<Arc<tokio::sync::RwLock<crate::server::session::Session>>> {
                None
            };
        crate::server::handlers::quest::battle_quest_win_talk(
            &mut conn.session,
            idtalking,
            data,
            &mut frames,
            &mut member,
        );
        for f in frames {
            out.send(f);
        }
    }
    conn.session.quest_steps.retain(|(n, _)| *n != 59411);
    conn.session.quest_steps.push((59411, 2));
    conn.session.select_menu = 40;
    out.send("F4441100140100000001010302000000000000F476");
    out.shutdown = true;
}

async fn handle_craft(
    _conn: &mut Conn,
    payload: &[u8],
    out: &mut HandleOutcome,
) {
    if payload.is_empty() {
        return;
    }
    // Craft ack / failure stub
    out.send("F4440200170E");
}

async fn handle_pet_equip(
    conn: &mut Conn,
    payload: &[u8],
    out: &mut HandleOutcome,
    pool: Option<&crate::db::pool::DbPool>,
) {
    if payload.len() < 2 || reject_if_in_battle(conn, out) {
        return;
    }
    let pet_stt = payload[0];
    if !(1..=4).contains(&pet_stt) {
        out.send(sys_msg_frame("Không tìm thấy võ tướng!"));
        return;
    }
    let item_slot = payload[1];
    let Some(item_pos) = conn
        .session
        .homdo
        .iter()
        .position(|i| i.slot == item_slot && i.id > 0)
    else {
        out.send(sys_msg_frame("Không tìm thấy vật phẩm!"));
        return;
    };
    let item = conn.session.homdo[item_pos].clone();
    let equip_pos = item.effective_equip_pos();
    if !(1..=6).contains(&equip_pos) {
        out.send(sys_msg_frame("Vật phẩm này không thể trang bị!"));
        return;
    }
    let Some(pet) = conn.session.pets.iter().find(|p| p.stt == pet_stt) else {
        out.send(sys_msg_frame("Không tìm thấy võ tướng!"));
        return;
    };
    if pet.level < item.lv {
        out.send(sys_msg_frame("Cấp độ võ tướng chưa đủ để trang bị!"));
        return;
    }
    let item_count = item.count;
    let equip_slot = pet_equip_slot(pet_stt, equip_pos);

    conn.session.homdo.remove(item_pos);
    let empty_homdo = InventoryItem {
        slot: item_slot,
        ..Default::default()
    };
    persist::upsert_item(pool, conn.session.id, "homdo", &empty_homdo).await;

    // Swap if pet already has an item in this slot
    let mut swapped_old: Option<InventoryItem> = None;
    if let Some(old_pos) = conn.session.trangbi.iter().position(|i| i.slot == equip_slot) {
        let mut old_item = conn.session.trangbi.remove(old_pos);
        old_item.slot = item_slot;
        persist::upsert_item(pool, conn.session.id, "homdo", &old_item).await;
        swapped_old = Some(old_item.clone());
        conn.session.homdo.push(old_item);
    }

    let mut equipped = item;
    equipped.slot = equip_slot;
    conn.session.trangbi.push(equipped.clone());
    persist::upsert_item(pool, conn.session.id, "trangbi", &equipped).await;

    conn.session.recompute_pet_stats();
    registry_update_if_online(&conn.session);
    if let Some(pet) = conn.session.pets.iter().find(|p| p.stt == pet_stt) {
        let pet_snap = pet.clone();
        persist::upsert_pet(pool, conn.session.id, &pet_snap).await;
    }

    out.send(format!("F44404001711{:02X}{:02X}", pet_stt, item_slot));
    out.send(format!("F44404001709{:02X}{:02X}", item_slot, item_count));
    if let Some(old_item) = &swapped_old {
        out.send(crate::server::inventory::item_added_frame(old_item));
    }
    if let Some(pet) = conn.session.pets.iter().find(|p| p.stt == pet_stt) {
        out.send(crate::server::spawn::pet_stat_frame(&conn.session, pet));
    }
}

async fn handle_pet_unequip(
    conn: &mut Conn,
    payload: &[u8],
    out: &mut HandleOutcome,
    pool: Option<&crate::db::pool::DbPool>,
) {
    if payload.len() < 2 || reject_if_in_battle(conn, out) {
        return;
    }
    let pet_stt = payload[0];
    if !(1..=4).contains(&pet_stt) {
        out.send(sys_msg_frame("Không tìm thấy võ tướng!"));
        return;
    }
    let equip_sub = payload[1];
    let target_trangbi_slot = if equip_sub < 10 {
        pet_equip_slot(pet_stt, equip_sub)
    } else {
        equip_sub
    };

    let Some(trangbi_pos) = conn
        .session
        .trangbi
        .iter()
        .position(|i| i.slot == target_trangbi_slot && i.id > 0)
    else {
        out.send(sys_msg_frame("Không tìm thấy trang bị!"));
        return;
    };

    let homdo_slot = if payload.len() >= 3
        && (1..=25).contains(&payload[2])
        && !conn.session.homdo.iter().any(|i| i.slot == payload[2])
    {
        payload[2]
    } else {
        let Some(slot) = crate::server::inventory::free_slot(&conn.session.homdo) else {
            out.send(sys_msg_frame("Túi đồ đã đầy!"));
            return; // Bag full
        };
        slot
    };

    let mut item = conn.session.trangbi.remove(trangbi_pos);
    item.slot = homdo_slot;
    conn.session.homdo.push(item.clone());

    let empty_trangbi = InventoryItem {
        slot: target_trangbi_slot,
        ..Default::default()
    };
    persist::upsert_item(pool, conn.session.id, "trangbi", &empty_trangbi).await;
    persist::upsert_item(pool, conn.session.id, "homdo", &item).await;

    conn.session.recompute_pet_stats();
    registry_update_if_online(&conn.session);
    if let Some(pet) = conn.session.pets.iter().find(|p| p.stt == pet_stt) {
        let pet_snap = pet.clone();
        persist::upsert_pet(pool, conn.session.id, &pet_snap).await;
    }

    out.send(format!(
        "F44405001712{:02X}{:02X}{:02X}",
        pet_stt, equip_sub, homdo_slot
    ));
    out.send(crate::server::inventory::item_added_frame(&item));
    if let Some(pet) = conn.session.pets.iter().find(|p| p.stt == pet_stt) {
        out.send(crate::server::spawn::pet_stat_frame(&conn.session, pet));
    }
}

async fn handle_battle_item(
    _conn: &mut Conn,
    payload: &[u8],
    out: &mut HandleOutcome,
) {
    if payload.len() < 3 {
        return;
    }
    out.send("F44402001714");
}

async fn handle_auxiliary_bag(
    conn: &mut Conn,
    _payload: &[u8],
    out: &mut HandleOutcome,
) {
    for item in &conn.session.tuideo {
        if item.id > 0 {
            out.send(crate::server::inventory::item_added_frame(item));
        }
    }
}

async fn handle_auxiliary_bag_move(
    _conn: &mut Conn,
    payload: &[u8],
    out: &mut HandleOutcome,
) {
    if payload.len() < 3 {
        return;
    }
    let from_slot = payload[0];
    let to_slot = payload[1];
    let count = payload[2];
    out.send(format!("F44405001725{:02X}{:02X}{:02X}", from_slot, to_slot, count));
}

async fn handle_warp_jail(
    conn: &mut Conn,
    _payload: &[u8],
    out: &mut HandleOutcome,
) {
    let map = 59401u16;
    let x = 402u16;
    let y = 775u16;
    conn.session.map_id = map;
    conn.session.map_x = x;
    conn.session.map_y = y;
    let id = conn.session.id;
    out.send("F44402001407");
    out.send(format!(
        "F4440D000C{}{}{}{}0000",
        encoder::le32(id),
        encoder::le16(map),
        encoder::le16(x),
        encoder::le16(y)
    ));
    out.send("F44402000504");
}

