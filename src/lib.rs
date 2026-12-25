//! ClickThrough for Sunrise.
//!
//! Right-click a wall sign, wall hanging sign, or wall banner attached to a
//! container to open the container, on either logical side: the server hook
//! cancels the marker's own use and opens the container's menu for the
//! clicking player instead. Hold your Sneak key to use the marker normally.
//! Only Survival and Creative players are redirected.
//!
//! Before opening, the server replays a direct use's checks against the
//! destination container itself: an outline ray must reach the marker, then
//! a second ray from just past the marker must hit the container (a marker
//! hit never counts as the destination hit), the player must be within
//! vanilla reach and may use both blocks, the container must sit inside the
//! world border, and a chest with a redstone conductor above it stays shut.
//! The checks below do not cover every vanilla container restriction.
//!
//! Item frames and glow item frames are redirected only when Sunrise exposes
//! the acting player's server context. Otherwise clicks retain vanilla behavior.
use mod_api::{
    self, BlockFace, ClipBlock, ClipFluid, ClipOutcome, CollisionContext, EntityInteractEvent,
    Flow, GameMode, Hand, Hooks, HostSide, InteractionResult, LevelRef, PlayerRef,
    RightClickBlockEvent, ServerHost, TriState,
};
use std::ops::ControlFlow;

/// Ray length for the validation rays: past any legitimate interaction, so
/// only the hit conditions can refuse.
const RAY_LENGTH: f64 = 8.0;

/// Reach mirroring the engine's own use validation: 5.0 in Creative, 4.5
/// otherwise, plus the engine's own 1.0 tolerance.
fn reach_for(game_mode: Option<GameMode>) -> f64 {
    if game_mode == Some(GameMode::Creative) {
        5.0 + 1.0
    } else {
        4.5 + 1.0
    }
}

#[derive(Default)]
struct Mod;

#[mod_api::sunrise_mod]
impl Hooks for Mod {
    fn entity_interact(
        &self,
        host: HostSide<'_>,
        event: &mut EntityInteractEvent<'_>,
    ) -> Option<InteractionResult> {
        let HostSide::Server(host) = host else {
            return None;
        };
        if event.hand != Hand::Main
            || !matches!(
                event.kind,
                "minecraft:item_frame" | "minecraft:glow_item_frame"
            )
        {
            return None;
        }
        let player = host.players().acting_player()?;
        if !player_clear(host, player) {
            return None;
        }
        let level = player.level(host)?;
        let frame = host.entity(u32::try_from(event.entity).ok()?)?;
        let body = player.body(host)?.entity();
        let eye = body.eye_position(host)?;
        let direction = body.view_vector(host)?;
        let reach = reach_for(player.game_mode(host));
        let end = std::array::from_fn(|i| eye[i] + direction[i] * reach);
        let hit = level
            .ray_trace_entities(host, eye, end, 0.0, Some(body))?
            .into_iter()
            .next()?;
        if hit.entity != frame {
            return None;
        }
        let block_ray = level.clip(
            host,
            eye,
            hit.location,
            ClipBlock::Outline,
            ClipFluid::None,
            CollisionContext::Empty,
        );
        if !matches!(block_ray, Ok(ClipOutcome::Miss)) || !within_reach(eye, hit.location, reach) {
            return None;
        }
        let frame_pos = frame.position(host)?;
        let (marker, container, face) = frame_support(frame_pos)?;
        if !is_container_at(host, level, container) {
            return None;
        }
        let border = level.world_border(host)?;
        let [x, _, z] = block_center(container);
        if !(border[0] <= x && x <= border[2] && border[1] <= z && z <= border[3]) {
            return None;
        }
        let Ok(ClipOutcome::Hit(hit)) = level.clip(
            host,
            hit.location,
            block_center(container),
            ClipBlock::Outline,
            ClipFluid::None,
            CollisionContext::Empty,
        ) else {
            return None;
        };
        if hit.block != container || !within_reach(eye, hit.location, reach) {
            return None;
        }
        if !may_use(host, player, marker, face, event.stack)
            || !may_use(host, player, container, hit.face, event.stack)
        {
            return None;
        }
        if !container_unblocked(host, level, container) {
            return None;
        }
        let entity = host.block_entity(level, container)?;
        if player.open_menu(host, entity) != Ok(true) {
            return None;
        }
        Some(InteractionResult::Success)
    }

    fn right_click_block(&self, host: HostSide<'_>, event: &mut RightClickBlockEvent<'_>) -> Flow {
        let HostSide::Server(host) = host else {
            // Let the click through to the server; only the server redirects.
            return Flow::Continue;
        };
        let click = event.click;
        if click.hand != Hand::Main {
            return Flow::Continue;
        }
        let Some(player) = host.player(click.player) else {
            return Flow::Continue;
        };
        if !player_clear(host, player) {
            return Flow::Continue;
        }
        let Some(level) = player.level(host) else {
            return Flow::Continue;
        };
        let Some(container) = container_for_marker(host, level, click.pos) else {
            return Flow::Continue;
        };
        if !destination_clear(
            host,
            level,
            player,
            click.player_entity_id,
            click.pos,
            container,
            click.stack,
            click.hit.point,
            click.hit.face,
        ) {
            return Flow::Continue;
        }
        let Some(entity) = host.block_entity(level, container) else {
            return Flow::Continue;
        };
        if player.open_menu(host, entity) != Ok(true) {
            return Flow::Continue;
        }
        *event.use_block = TriState::False;
        *event.use_item = TriState::False;
        *event.cancellation_result = InteractionResult::Fail;
        Flow::Cancel
    }
}

/// Whether the mod redirects this player's clicks: Survival and Creative
/// players who are not sneaking. Spectators, adventure players and fake
/// players keep vanilla behavior.
fn player_clear(host: &dyn ServerHost, player: PlayerRef) -> bool {
    if !matches!(
        player.game_mode(host),
        Some(GameMode::Survival) | Some(GameMode::Creative)
    ) {
        return false;
    }
    if player.is_secondary_use_active(host) == Some(true) {
        return false;
    }
    true
}

/// The container behind a wall sign, wall hanging sign or wall banner at
/// `marker`, or `None` when the marker or what is behind it does not qualify.
fn container_for_marker(
    host: &dyn ServerHost,
    level: LevelRef,
    marker: [i32; 3],
) -> Option<[i32; 3]> {
    let name = level.block_state(host, marker)?.block().id(host)?;
    if !is_marker(name) {
        return None;
    }
    let facing = level.block_property(host, marker, "facing")?;
    let normal = face_normal(&facing)?;
    let container = [
        marker[0] - normal[0],
        marker[1] - normal[1],
        marker[2] - normal[2],
    ];
    is_container_at(host, level, container).then_some(container)
}

/// Whether the block at `pos` is a container the mod opens.
fn is_container_at(host: &dyn ServerHost, level: LevelRef, pos: [i32; 3]) -> bool {
    level
        .block_state(host, pos)
        .is_some_and(|state| state.block().id(host).is_some_and(is_container))
}

/// The full destination validation for a marker click: the marker is hit
/// through a clear outline ray, then a second ray starting just past the
/// marker must hit the container itself (a marker hit never counts), the
/// player is within vanilla reach of the destination, may use both blocks
/// (held stack or empty hand alike), the container sits inside the world
/// border, and a chest with a redstone conductor above it stays shut.
/// The checks below do not cover every vanilla container restriction.
#[allow(clippy::too_many_arguments)]
fn destination_clear(
    host: &mut dyn ServerHost,
    level: LevelRef,
    player: PlayerRef,
    player_entity: i32,
    marker: [i32; 3],
    container: [i32; 3],
    stack: Option<&mod_api::ItemStack>,
    hit_point: [f64; 3],
    hit_face: [i32; 3],
) -> bool {
    let Ok(entity_id) = u32::try_from(player_entity) else {
        return false;
    };
    let Some(eye) = host
        .entity(entity_id)
        .and_then(|entity| entity.eye_position(host))
    else {
        return false;
    };
    let reach = reach_for(player.game_mode(host));
    // The marker's outline is hit with nothing in between.
    let Ok(ClipOutcome::Hit(marker_hit)) = level.clip(
        host,
        eye,
        ray_toward(eye, hit_point),
        ClipBlock::Outline,
        ClipFluid::None,
        CollisionContext::Empty,
    ) else {
        return false;
    };
    if marker_hit.block != marker || !within_reach(eye, marker_hit.location, reach) {
        return false;
    }
    // The container's outline is hit by a ray that starts just past the
    // marker: only the selected marker is skipped.
    let step = unit_toward(block_center(marker), block_center(container));
    let past_marker: [f64; 3] = [
        block_center(marker)[0] + step[0] * 0.51,
        block_center(marker)[1] + step[1] * 0.51,
        block_center(marker)[2] + step[2] * 0.51,
    ];
    let Ok(ClipOutcome::Hit(container_hit)) = level.clip(
        host,
        past_marker,
        ray_toward(past_marker, block_center(container)),
        ClipBlock::Outline,
        ClipFluid::None,
        CollisionContext::Empty,
    ) else {
        return false;
    };
    if container_hit.block != container || !within_reach(eye, container_hit.location, reach) {
        return false;
    }
    // The normal block interaction checks, on both blocks, held stack or
    // empty hand alike.
    let Some(marker_face) = face_of(hit_face) else {
        return false;
    };
    if !may_use(host, player, marker, marker_face, stack) {
        return false;
    }
    if !may_use(host, player, container, container_hit.face, stack) {
        return false;
    }
    // The container sits inside the world border.
    if let Some(border) = level.world_border(host) {
        let [x, _, z] = block_center(container);
        if !(border[0] <= x && x <= border[2] && border[1] <= z && z <= border[3]) {
            return false;
        }
    }
    if !container_unblocked(host, level, container) {
        return false;
    }
    true
}

/// Derive the attachment block from the center of a vanilla item-frame box.
fn frame_support(center: [f64; 3]) -> Option<([i32; 3], [i32; 3], BlockFace)> {
    if center
        .iter()
        .any(|v| !v.is_finite() || *v < i32::MIN as f64 + 2.0 || *v > i32::MAX as f64 - 2.0)
    {
        return None;
    }
    let marker = center.map(|v| v.floor() as i32);
    let frac = std::array::from_fn::<_, 3, _>(|i| center[i] - f64::from(marker[i]));
    let mut normal = [0; 3];
    for i in 0..3 {
        if (frac[i] - 0.03125).abs() < 0.0001 {
            normal[i] = 1;
        } else if (frac[i] - 0.96875).abs() < 0.0001 {
            normal[i] = -1;
        } else if (frac[i] - 0.5).abs() > 0.0001 {
            return None;
        }
    }
    if normal.iter().filter(|&&v| v != 0).count() != 1 {
        return None;
    }
    let container = std::array::from_fn(|i| marker[i] - normal[i]);
    Some((marker, container, face_of(normal)?))
}

fn chest_partner_step(kind: &str, facing: &str) -> Option<[i32; 3]> {
    let [x, _, z] = face_normal(facing)?;
    match kind {
        "left" => Some([-z, 0, x]),
        "right" => Some([z, 0, -x]),
        _ => None,
    }
}

fn chest_half_unblocked(host: &dyn ServerHost, level: LevelRef, pos: [i32; 3]) -> bool {
    let above = [pos[0], pos[1] + 1, pos[2]];
    if level.is_redstone_conductor(host, above) != Some(false) {
        return false;
    }
    let min = above.map(f64::from);
    let max = min.map(|v| v + 1.0);
    let mut blocked = false;
    let visited = level.visit_entities_in(host, min, max, &mut |entity| match entity.kind(host) {
        Some(kind) if kind.id(host).is_some_and(|id| id != "minecraft:cat") => {
            ControlFlow::Continue(())
        }
        _ => {
            blocked = true;
            ControlFlow::Break(())
        }
    });
    visited.is_ok() && !blocked
}

fn container_unblocked(host: &dyn ServerHost, level: LevelRef, container: [i32; 3]) -> bool {
    if !is_chest_at(host, level, container) {
        return true;
    }
    if !chest_half_unblocked(host, level, container) {
        return false;
    }
    let Some(kind) = level.block_property(host, container, "type") else {
        return false;
    };
    if kind == "single" {
        return true;
    }
    let Some(facing) = level.block_property(host, container, "facing") else {
        return false;
    };
    let Some(step) = chest_partner_step(&kind, &facing) else {
        return false;
    };
    let other = std::array::from_fn(|i| container[i] + step[i]);
    let Some(own) = level.block_state(host, container) else {
        return false;
    };
    let Some(partner) = level.block_state(host, other) else {
        return false;
    };
    let opposite = if kind == "left" { "right" } else { "left" };
    // Only a matching second half is combined by the game's menu provider.
    if own.block().id(host).is_none()
        || own.block().id(host) != partner.block().id(host)
        || level.block_property(host, other, "type").as_deref() != Some(opposite)
        || level.block_property(host, other, "facing").as_deref() != Some(&facing)
    {
        return true;
    }
    chest_half_unblocked(host, level, other)
}

/// Whether the player may use the block at `pos` clicked on `face`: the
/// normal interaction check, with a held stack or an empty hand (which
/// falls back to the player's build permission, matching what an empty
/// use checks).
fn may_use(
    host: &dyn ServerHost,
    player: PlayerRef,
    pos: [i32; 3],
    face: BlockFace,
    stack: Option<&mod_api::ItemStack>,
) -> bool {
    match stack {
        Some(stack) => player.may_use_item_at(host, pos, face, stack) == Some(true),
        None => player.may_build(host) == Some(true),
    }
}

fn is_marker(name: &str) -> bool {
    name.ends_with("_wall_sign")
        || name.ends_with("_wall_hanging_sign")
        || name.ends_with("_wall_banner")
}

fn is_container(name: &str) -> bool {
    name == "minecraft:chest"
        || name == "minecraft:trapped_chest"
        || name.ends_with("shulker_box")
        || matches!(
            name,
            "minecraft:ender_chest"
                | "minecraft:barrel"
                | "minecraft:hopper"
                | "minecraft:dispenser"
                | "minecraft:dropper"
                | "minecraft:crafter"
                | "minecraft:furnace"
                | "minecraft:blast_furnace"
                | "minecraft:smoker"
                | "minecraft:brewing_stand"
        )
}

fn is_chest_at(host: &dyn ServerHost, level: LevelRef, pos: [i32; 3]) -> bool {
    level.block_state(host, pos).is_some_and(|state| {
        matches!(
            state.block().id(host).as_deref(),
            Some("minecraft:chest" | "minecraft:trapped_chest")
        )
    })
}

fn face_normal(face: &str) -> Option<[i32; 3]> {
    match face {
        "north" => Some([0, 0, -1]),
        "south" => Some([0, 0, 1]),
        "west" => Some([-1, 0, 0]),
        "east" => Some([1, 0, 0]),
        _ => None,
    }
}

fn face_of(normal: [i32; 3]) -> Option<BlockFace> {
    match normal {
        [0, -1, 0] => Some(BlockFace::Down),
        [0, 1, 0] => Some(BlockFace::Up),
        [0, 0, -1] => Some(BlockFace::North),
        [0, 0, 1] => Some(BlockFace::South),
        [-1, 0, 0] => Some(BlockFace::West),
        [1, 0, 0] => Some(BlockFace::East),
        _ => None,
    }
}

fn block_center(pos: [i32; 3]) -> [f64; 3] {
    std::array::from_fn(|axis: usize| f64::from(pos[axis]) + 0.5)
}

/// A unit step from `from` toward `at`, or zero when they coincide.
fn unit_toward(from: [f64; 3], at: [f64; 3]) -> [f64; 3] {
    let delta: [f64; 3] = std::array::from_fn(|axis: usize| at[axis] - from[axis]);
    let length = delta.iter().map(|d| d * d).sum::<f64>().sqrt();
    if length < 1e-6 {
        return [0.0; 3];
    }
    std::array::from_fn(|axis: usize| delta[axis] / length)
}

/// A ray from `eye` toward `at`, long enough to reach any block the game
/// would let the player touch.
fn ray_toward(eye: [f64; 3], at: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|axis: usize| eye[axis] + unit_toward(eye, at)[axis] * RAY_LENGTH)
}

/// Whether `point` is within `reach` of `eye`.
fn within_reach(eye: [f64; 3], point: [f64; 3], reach: f64) -> bool {
    (0..3)
        .map(|axis| eye[axis] - point[axis])
        .map(|d| d * d)
        .sum::<f64>()
        <= reach * reach
}

#[cfg(test)]
mod frame_tests {
    use super::*;

    #[test]
    fn attachment_geometry_covers_every_face_and_negative_coordinates() {
        for (offset, expected) in [
            ([0.5, 0.03125, 0.5], [0, -1, 0]),
            ([0.5, 0.96875, 0.5], [0, 1, 0]),
            ([0.5, 0.5, 0.03125], [0, 0, -1]),
            ([0.5, 0.5, 0.96875], [0, 0, 1]),
            ([0.03125, 0.5, 0.5], [-1, 0, 0]),
            ([0.96875, 0.5, 0.5], [1, 0, 0]),
        ] {
            let base = [-7, 64, 11];
            let center = std::array::from_fn(|i| f64::from(base[i]) + offset[i]);
            let (marker, support, _) = frame_support(center).unwrap();
            assert_eq!(marker, base);
            assert_eq!(support, std::array::from_fn(|i| base[i] + expected[i]));
        }
    }
    #[test]
    fn double_chest_partner_follows_facing_and_half() {
        assert_eq!(chest_partner_step("left", "north"), Some([1, 0, 0]));
        assert_eq!(chest_partner_step("right", "north"), Some([-1, 0, 0]));
        assert_eq!(chest_partner_step("left", "east"), Some([0, 0, 1]));
        assert_eq!(chest_partner_step("single", "north"), None);
        assert_eq!(chest_partner_step("left", "up"), None);
    }
    #[test]
    fn malformed_centers_are_refused() {
        assert!(frame_support([0.5, 0.5, 0.5]).is_none());
        assert!(frame_support([f64::NAN, 0.5, 0.03125]).is_none());
        assert!(frame_support([0.03125, 0.03125, 0.5]).is_none());
    }
}
