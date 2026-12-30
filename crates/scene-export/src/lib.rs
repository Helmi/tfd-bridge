mod ballistics;
mod consumables;
pub mod constants;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::fs::File;
use std::io::Cursor;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Serialize;
use sha2::{Digest, Sha256};
use wows_battle_world::scan::{WorldScanCollector, scan_replay_world};
use wows_battle_world::view::BattleView;
use wows_minimap_renderer::MINIMAP_SIZE;
use wows_minimap_renderer::assets::{load_map_image, load_map_info, load_powerup_icons, load_ribbon_icons};
use wows_minimap_renderer::map_data::MapInfo;
use wows_replays::ReplayFile;
use wows_replays::analyzer::decoder::{DecodedPacketPayload, PacketDecoder};
use wows_replays::game_constants::GameConstants;
use wows_replays::nested_property_path::{PropertyNestLevel, UpdateAction};
use wows_replays::packet2::{Packet, PacketType, PacketTypeId, Parser, RawPacketIterator};
use wows_replays::types::{EntityId, GameClock, WorldPos};
use wowsunpack::data::{ResourceLoader, Version};
use wowsunpack::game_data;
use wowsunpack::game_assets::{GuiAsset, GuiAssetDir};
use wowsunpack::game_params::provider::GameMetadataProvider;
use wowsunpack::game_params::types::{
    AmmoType, GameParamProvider, PlaneCategory, Species, is_secondary_ammo,
};
use wowsunpack::game_types::{CollisionType, ShellHitType, DamageStatCategory, Ribbon};
use wowsunpack::rpc::typedefs::ArgValue;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReplayScene {
    schema: &'static str,
    version: u32,
    replay: ReplayInfo,
    map: MapDescriptor,
    assets: SceneAssets,
    teams: Vec<TeamDescriptor>,
    entities: Vec<EntityDescriptor>,
    aviation: BTreeMap<String, PlaneDescriptor>,
    wards: Vec<WardRecord>,
    tracks: SceneTracks,
    events: SceneEvents,
    coverage: Coverage,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SceneAssets {
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_silhouette: Option<String>,
    powerup_icons: BTreeMap<String, String>,
    plane_icons: BTreeMap<String, String>,
    ribbons: BTreeMap<String, RibbonDescriptor>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReplayInfo {
    id: String,
    /// Decimal string so browser code never rounds a 64-bit battle identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    arena_unique_id: Option<String>,
    name: String,
    source_sha256: String,
    game_build: String,
    /// Short "major.minor" client version, e.g. "15.5" (from clientVersionFromExe).
    #[serde(skip_serializing_if = "Option::is_none")]
    game_version_short: Option<String>,
    /// Raw `matchGroup` from the replay meta (e.g. "pvp", "ranked", "clan");
    /// the web player maps it to a friendly battle-type label.
    #[serde(skip_serializing_if = "Option::is_none")]
    battle_type: Option<String>,
    /// Raw WoWS wall-clock `dateTime`, e.g. "16.02.2026 19:05:19".
    #[serde(skip_serializing_if = "Option::is_none")]
    date_time: Option<String>,
    /// Whether the recording captured the whole battle. False when a `BattleEnd`
    /// was never observed — i.e. the player exited before the battle finished.
    complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<&'static str>,
    duration_ms: i64,
    battle_start_ms: i64,
    perspective: Perspective,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Perspective {
    player_name: String,
    team_id: String,
    entity_id: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MapDescriptor {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    image_url: Option<String>,
    coordinate_space: &'static str,
    space_size: i32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TeamDescriptor {
    id: String,
    name: String,
    color: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct EntityDescriptor {
    id: String,
    team_id: String,
    relation: String,
    player_name: String,
    clan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    division_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    division_label: Option<char>,
    ship_name: String,
    ship_code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tier: Option<u32>,
    species: String,
    max_hp: f32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SceneTracks {
    ships: BTreeMap<String, Vec<ShipSample>>,
    scores: Vec<ScoreSample>,
    owner_stats: Vec<OwnerStatsSample>,
    caps: Vec<CapSample>,
    buffs: Vec<BuffSample>,
    smoke: Vec<SmokeSample>,
    planes: Vec<PlaneSample>,
}

/// Absolute self-player counters at a replay timestamp, not post-battle totals.
#[derive(Debug, Clone, Serialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
struct OwnerStatsSample {
    t: i64,
    damage: f64,
    potential_damage: f64,
    spotting_damage: f64,
    ribbons: BTreeMap<String, usize>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RibbonDescriptor {
    label: String,
    icon_key: String,
    is_subribbon: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_url: Option<String>,
}

fn push_owner_stats(track: &mut Vec<OwnerStatsSample>, mut sample: OwnerStatsSample) {
    if let Some(last) = track.last() {
        let time = sample.t;
        sample.t = last.t;
        if *last == sample { return; }
        sample.t = time;
    }
    track.push(sample);
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct ShipSample {
    t: i64,
    x: f32,
    y: f32,
    heading_deg: f32,
    course_deg: f32,
    hp: f32,
    max_hp: f32,
    alive: bool,
    visible: bool,
    last_known: bool,
    detected_by_enemy: bool,
    submerged: bool,
    hp_stale: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct ScoreSample {
    t: i64,
    teams: BTreeMap<String, i64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct CapSample {
    t: i64,
    id: String,
    x: Option<f32>,
    y: Option<f32>,
    radius: f32,
    owner_team_id: String,
    invader_team_id: String,
    progress: f64,
    time_remaining: f64,
    has_invaders: bool,
    contested: bool,
    enabled: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct BuffSample {
    t: i64,
    id: String,
    x: f32,
    y: f32,
    radius: f32,
    active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    activation_at: Option<i64>,
    team_id: Option<String>,
    marker_name: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SceneEvents {
    salvos: Vec<SalvoEvent>,
    torpedoes: Vec<TorpedoTrack>,
    kills: Vec<KillEvent>,
    hits: Vec<HitEvent>,
    consumables: Vec<ConsumableEvent>,
    chat: Vec<ChatEvent>,
    pickups: Vec<PickupEvent>,
}

/// One main-battery shell striking a ship: who fired, who was hit, the shell
/// type, and the penetration quality. Used to attribute HP losses.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct HitEvent {
    t: i64,
    attacker_id: String,
    victim_id: String,
    /// AP | HE | SAP when the hit matched a salvo whose projectile resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    ammo_type: Option<String>,
    /// penetration | citadel | overpen | shatter | ricochet | underwater.
    quality: String,
}

/// A smoke screen's puff cloud at one point in time. Puffs accumulate while
/// the screen is being laid and the whole entity disappears on dissipation.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct SmokeSample {
    t: i64,
    id: String,
    active: bool,
    radius: f32,
    points: Vec<Point>,
}

/// Sparse position samples for one squadron generation. Static facts about
/// the squadron live in the scene-level `aviation` descriptor map.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct PlaneSample {
    t: i64,
    id: String,
    x: f32,
    y: f32,
    active: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlaneDescriptor {
    id: String,
    owner_id: String,
    team_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<String>,
    /// Game plane-icon subdirectory (controllable | consumables | airsupport).
    #[serde(skip_serializing_if = "Option::is_none")]
    icon_dir: Option<String>,
    /// Game plane-icon base name (fighter | bomber_he | torpedo_regular | …),
    /// resolved the same way the minimap renderer resolves squadron icons.
    #[serde(skip_serializing_if = "Option::is_none")]
    icon_base: Option<String>,
}

/// A stationary fighter-patrol ward: fixed circle with an add/remove lifetime.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct WardRecord {
    id: String,
    owner_id: String,
    x: f32,
    y: f32,
    radius: f32,
    added_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    removed_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConsumableEvent {
    t: i64,
    ship_id: String,
    name: String,
    duration_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    visual: Option<consumables::ConsumableVisual>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ChatEvent {
    t: i64,
    sender_id: String,
    sender_name: String,
    channel: String,
    message: String,
}

/// One Arms Race pickup resolved to the collecting ship and, when the zone
/// geometry allows it, the exact zone that was collected.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PickupEvent {
    t: i64,
    owner_id: String,
    team_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    zone_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    marker_name: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SalvoEvent {
    id: String,
    t: i64,
    owner_id: String,
    /// AP | HE | SAP | raw game string, when the projectile param resolves.
    #[serde(skip_serializing_if = "Option::is_none")]
    ammo_type: Option<String>,
    /// Secondary-battery (ATBA) salvo; omitted for main battery.
    #[serde(skip_serializing_if = "is_false")]
    secondary: bool,
    projectiles: Vec<ShellEvent>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ShellEvent {
    id: String,
    origin: Point,
    target: Point,
    flight_ms: i64,
    speed: f32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    path: Vec<ShellSample>,
    /// True when endpoint and arrival time came from a recorded collision,
    /// rather than the launch packet's predicted trajectory.
    impact_recorded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    impact_target_guess_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct ShellSample {
    t: i64,
    x: f32,
    y: f32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TorpedoTrack {
    id: String,
    owner_id: String,
    launched_at: i64,
    ended_at: Option<i64>,
    samples: Vec<TorpedoSample>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct TorpedoSample {
    t: i64,
    x: f32,
    y: f32,
    heading_deg: f32,
    speed: f32,
    armed: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct KillEvent {
    t: i64,
    killer_id: String,
    victim_id: String,
    cause: String,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
struct Point {
    x: f32,
    y: f32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Coverage {
    mode: &'static str,
    honest_visibility: bool,
    warning: &'static str,
}

struct SceneCollector<'a> {
    metadata: &'a GameMetadataProvider,
    version: Version,
    map_info: MapInfo,
    entities: BTreeMap<String, EntityDescriptor>,
    ship_param_ids: HashMap<String, wows_replays::types::GameParamId>,
    ships: BTreeMap<String, Vec<ShipSample>>,
    scores: Vec<ScoreSample>,
    owner_stats: Vec<OwnerStatsSample>,
    caps: Vec<CapSample>,
    last_caps: HashMap<usize, CapSample>,
    ribbon_definitions: BTreeMap<String, RibbonDescriptor>,
    buffs: Vec<BuffSample>,
    last_buffs: HashMap<String, BuffSample>,
    buff_activation_at: HashMap<String, i64>,
    salvos: Vec<SalvoEvent>,
    seen_salvos: HashSet<(u32, u32, i64)>,
    torpedoes: Vec<TorpedoTrack>,
    torpedo_indexes: HashMap<(u32, u32), usize>,
    active_torpedoes: HashSet<(u32, u32)>,
    kills: Vec<KillEvent>,
    seen_kills: usize,
    hits: Vec<HitEvent>,
    smoke: Vec<SmokeSample>,
    last_smoke: HashMap<String, SmokeSample>,
    planes: Vec<PlaneSample>,
    last_planes: HashMap<String, PlaneSample>,
    plane_descriptors: BTreeMap<String, PlaneDescriptor>,
    plane_generations: HashMap<u64, u32>,
    active_plane_scene_ids: HashMap<u64, String>,
    wards: Vec<WardRecord>,
    ward_indexes: HashMap<u64, usize>,
    consumables: Vec<ConsumableEvent>,
    seen_consumables: HashSet<(u32, String, i64)>,
    chat: Vec<ChatEvent>,
    seen_chat: usize,
    pickups: Vec<PickupEvent>,
    pending_pickups: Vec<(i64, Vec<u32>)>,
    buff_zone_params: HashMap<String, i64>,
    battle_start_ms: Option<i64>,
    battle_end_ms: Option<i64>,
    winning_team: Option<i8>,
    last_clock_ms: i64,
    arena_unique_id: Option<String>,
}

impl<'a> SceneCollector<'a> {
    fn new(map_info: MapInfo, metadata: &'a GameMetadataProvider, version: Version) -> Self {
        Self {
            metadata,
            version,
            map_info,
            entities: BTreeMap::new(),
            ship_param_ids: HashMap::new(),
            ships: BTreeMap::new(),
            scores: Vec::new(),
            owner_stats: Vec::new(),
            ribbon_definitions: BTreeMap::new(),
            caps: Vec::new(),
            last_caps: HashMap::new(),
            buffs: Vec::new(),
            last_buffs: HashMap::new(),
            buff_activation_at: HashMap::new(),
            salvos: Vec::new(),
            seen_salvos: HashSet::new(),
            torpedoes: Vec::new(),
            torpedo_indexes: HashMap::new(),
            active_torpedoes: HashSet::new(),
            kills: Vec::new(),
            seen_kills: 0,
            hits: Vec::new(),
            smoke: Vec::new(),
            last_smoke: HashMap::new(),
            planes: Vec::new(),
            last_planes: HashMap::new(),
            plane_descriptors: BTreeMap::new(),
            plane_generations: HashMap::new(),
            active_plane_scene_ids: HashMap::new(),
            wards: Vec::new(),
            ward_indexes: HashMap::new(),
            consumables: Vec::new(),
            seen_consumables: HashSet::new(),
            chat: Vec::new(),
            seen_chat: 0,
            pickups: Vec::new(),
            pending_pickups: Vec::new(),
            buff_zone_params: HashMap::new(),
            battle_start_ms: None,
            battle_end_ms: None,
            winning_team: None,
            last_clock_ms: 0,
            arena_unique_id: None,
        }
    }

    fn observe_view(&mut self, packet: &Packet<'_, '_>, view: &BattleView<'_>) {
        let clock = packet.clock;
        let now = ms(clock);
        self.last_clock_ms = self.last_clock_ms.max(now);
        if let PacketType::BattleResults(results) = &packet.payload {
            self.arena_unique_id = arena_id_from_results(results).or(self.arena_unique_id.take());
        }
        self.battle_start_ms = view.battle_start_clock().map(ms).or(self.battle_start_ms);
        self.battle_end_ms = view.battle_end_clock().map(ms).or(self.battle_end_ms);

        self.collect_entities(view);
        self.collect_ships(clock, view);
        self.collect_scores(now, view);
        self.collect_owner_stats(now, view);
        self.collect_caps(now, view);
        self.collect_buffs(now, view);
        self.collect_salvos(view);
        self.collect_torpedoes(now, view);
        self.collect_kills(view);
        self.collect_hits(view);
        self.collect_smoke(now, view);
        self.collect_planes(now, view);
        self.collect_wards(now, view);
        self.collect_consumables(view);
        self.collect_chat(view);
        self.resolve_pickups(now);
    }

    fn collect_owner_stats(&mut self, now: i64, view: &BattleView<'_>) {
        let mut sample = OwnerStatsSample { t: now, ..Default::default() };
        // Mirror the toolkit renderer's Enemy / Agro / Spot aggregation.
        for ((_, category), entry) in view.self_damage_stats() {
            if !entry.total.is_finite() || entry.total < 0.0 { continue; }
            match category.known() {
                Some(DamageStatCategory::Enemy) => sample.damage += entry.total,
                Some(DamageStatCategory::Agro) => sample.potential_damage += entry.total,
                Some(DamageStatCategory::Spot) => sample.spotting_damage += entry.total,
                _ => {},
            }
        }
        for (ribbon, count) in view.self_ribbons() {
            if *count == 0 { continue; }
            let key = ribbon.translation_key().map(str::to_owned)
                .unwrap_or_else(|| format!("UNKNOWN_{ribbon:?}"));
            sample.ribbons.insert(key.clone(), *count);
            self.ribbon_definitions.entry(key.clone()).or_insert_with(|| {
                let translated = ribbon.translation_key().and_then(|key|
                    wowsunpack::game_params::translations::translate_ribbon(key, self.metadata as &dyn ResourceLoader));
                match translated {
                    Some(value) => RibbonDescriptor { label: value.display_name, icon_key: value.icon_key, is_subribbon: value.is_subribbon, image_url: None },
                    None => RibbonDescriptor { label: key, icon_key: String::new(), is_subribbon: false, image_url: None },
                }
            });
        }
        push_owner_stats(&mut self.owner_stats, sample);
    }

    fn collect_entities(&mut self, view: &BattleView<'_>) {
        for (entity_id, player) in view.player_entities() {
            let id = entity_id.to_string();
            let state = player.initial_state();
            let division_id = (state.division_id() > 0).then(|| state.division_id().to_string());
            if let Some(entity) = self.entities.get_mut(&id) {
                entity.division_id = division_id;
                continue;
            }
            self.ship_param_ids.insert(id.clone(), player.vehicle().id());
            let state = player.initial_state();
            let relation = player.relation().name().to_ascii_lowercase();
            let species = player
                .vehicle()
                .species()
                .and_then(|recognized| {
                    recognized
                        .known()
                        .map(|known| known.name().to_ascii_lowercase())
                        .or_else(|| recognized.unknown().cloned())
                })
                .map(normalize_species)
                .unwrap_or_else(|| "unknown".to_string());
            let clan = (!state.clan().is_empty()).then(|| state.clan().to_string());
            self.entities.insert(
                id.clone(),
                EntityDescriptor {
                    id,
                    team_id: state.team_id().to_string(),
                    relation,
                    player_name: state.username().to_string(),
                    clan,
                    division_id,
                    division_label: None,
                    ship_name: self
                        .metadata
                        .localized_name_from_param(player.vehicle())
                        .unwrap_or_else(|| fallback_ship_name(player.vehicle().name())),
                    ship_code: player.vehicle().index().to_string(),
                    tier: player
                        .vehicle()
                        .vehicle()
                        .map(|vehicle| vehicle.level())
                        .filter(|level| (1..=11).contains(level)),
                    species,
                    max_hp: state.max_health().unwrap_or(0) as f32,
                },
            );
        }
    }

    fn collect_ships(&mut self, clock: GameClock, view: &BattleView<'_>) {
        let world_positions = view.positions();
        let minimap_positions = view.minimap_positions();
        let props = view.vehicle_props_all();
        let dead = view.dead_ships();
        let now = ms(clock);

        for entity in self.entities.values() {
            let entity_id = match entity.id.parse::<u32>() {
                Ok(raw) => EntityId::from(raw),
                Err(_) => continue,
            };
            let world = world_positions.get(&entity_id).copied();
            let minimap = minimap_positions.get(&entity_id).copied();
            if world.is_none() && minimap.is_none() {
                continue;
            }

            let world_fresh = world.is_some_and(|t| same_clock(t.last_updated, clock));
            let minimap_fresh = minimap.is_some_and(|m| same_clock(m.last_updated, clock));
            // Match the toolkit renderer: use smooth world positions while the
            // ship is visible, and the preserved minimap position otherwise.
            let use_minimap = minimap.is_some_and(|m| world.is_none() || !m.visible);
            let point = if use_minimap {
                minimap.map(|m| self.project_minimap(&m.pos))
            } else {
                world
                    .map(|t| self.project_world(t.pos))
                    .or_else(|| minimap.map(|m| self.project_minimap(&m.pos)))
            };
            let Some(point) = point else { continue };

            // Minimap heading is compass-style: 0=north/up, clockwise positive.
            // World yaw uses the same compass convention.
            // MinimapPlacement is the toolkit's authoritative icon heading.
            // Do not alternate it with Transform3d yaw as packets from those
            // two sources arrive at different times.
            let heading_deg = minimap
                .map(|m| normalize_degrees(m.heading.value()))
                .or_else(|| world.map(|t| normalize_degrees(t.yaw.to_degrees().value())))
                .unwrap_or(0.0);

            let relation_is_enemy = entity.relation == "enemy";
            let visible = minimap.map(|m| m.visible).unwrap_or(!relation_is_enemy);
            let last_known = minimap.is_some() && !visible;
            let vehicle = props.get(&entity_id).copied();
            let previous = self.ships.get(&entity.id).and_then(|track| track.last());
            let max_hp = vehicle
                .and_then(|v| v.max_health())
                .filter(|v| *v > 0.0)
                .unwrap_or(entity.max_hp.max(1.0));
            let hp = vehicle
                .map(|v| v.health())
                .filter(|v| *v >= 0.0)
                .or_else(|| previous.map(|p| p.hp))
                .unwrap_or(max_hp);
            let alive =
                !dead.contains_key(&entity_id) && vehicle.map(|v| v.is_alive()).unwrap_or(true);
            let detected_by_enemy =
                !relation_is_enemy && vehicle.map(|v| v.visibility_flags().is_some_and(|f| f.raw() != 0)).unwrap_or(false);
            let submerged = vehicle.map(|v| v.is_invisible()).unwrap_or(false);

            let course_deg = derive_course(previous, now, point, heading_deg, visible);
            let sample = ShipSample {
                t: now,
                x: point.x,
                y: point.y,
                heading_deg,
                course_deg,
                hp,
                max_hp,
                alive,
                visible,
                last_known,
                detected_by_enemy,
                submerged,
                hp_stale: relation_is_enemy && !visible,
            };

            let source_updated = world_fresh || minimap_fresh;
            let semantic_changed = previous.is_none_or(|old| {
                old.hp != sample.hp
                    || old.max_hp != sample.max_hp
                    || old.alive != sample.alive
                    || old.visible != sample.visible
                    || old.last_known != sample.last_known
                    || old.detected_by_enemy != sample.detected_by_enemy
                    || old.submerged != sample.submerged
            });
            let motion_changed = previous.is_none_or(|old| {
                distance(old.x, old.y, sample.x, sample.y) > 0.000_01
                    || angular_distance(old.heading_deg, sample.heading_deg) > 0.05
            });
            if previous.is_none() || semantic_changed || (source_updated && motion_changed) {
                let track = self.ships.entry(entity.id.clone()).or_default();
                if track.last().is_some_and(|old| old.t == now) {
                    *track.last_mut().expect("track has a last sample") = sample;
                } else {
                    track.push(sample);
                }
            }
        }
    }

    fn collect_scores(&mut self, now: i64, view: &BattleView<'_>) {
        let teams: BTreeMap<String, i64> = view
            .team_scores()
            .iter()
            .map(|score| (score.team_index.to_string(), score.score))
            .collect();
        if teams.is_empty() {
            return;
        }
        if self.scores.last().is_none_or(|last| last.teams != teams) {
            self.scores.push(ScoreSample { t: now, teams });
        }
    }

    fn collect_caps(&mut self, now: i64, view: &BattleView<'_>) {
        for cap in view.capture_points() {
            let point = cap.position.map(|position| self.project_world(position));
            let sample = CapSample {
                t: now,
                id: cap_label(cap.index),
                x: point.map(|p| p.x),
                y: point.map(|p| p.y),
                radius: self
                    .map_info
                    .world_distance_to_minimap(cap.radius.unwrap_or(0.0), MINIMAP_SIZE)
                    / MINIMAP_SIZE as f32,
                owner_team_id: cap.team_id.to_string(),
                invader_team_id: cap.invader_team.to_string(),
                progress: cap.progress.0,
                time_remaining: cap.progress.1,
                has_invaders: cap.has_invaders,
                contested: cap.both_inside,
                enabled: cap.is_enabled,
            };
            let changed = self.last_caps.get(&cap.index).is_none_or(|last| {
                let mut comparable = sample.clone();
                comparable.t = last.t;
                *last != comparable
            });
            if changed {
                self.last_caps.insert(cap.index, sample.clone());
                self.caps.push(sample);
            }
        }
    }

    fn collect_buffs(&mut self, now: i64, view: &BattleView<'_>) {
        let zones = view.buff_zones();
        let current_ids: HashSet<String> = zones.keys().map(ToString::to_string).collect();

        for (entity_id, zone) in zones {
            let id = entity_id.to_string();
            if let Some(params_id) = zone.drop_params_id {
                self.buff_zone_params
                    .insert(id.clone(), params_id.raw() as i64);
            }
            let point = self.project_world(zone.position);
            let marker_name = zone.drop_params_id.and_then(|params_id| {
                let param = GameParamProvider::game_param_by_id(self.metadata, params_id)?;
                let drop = param.drop_data()?;
                if zone.team_id >= 0 {
                    drop.marker_name_active()
                } else {
                    drop.marker_name_inactive()
                }
                .map(str::to_string)
            });
            let sample = BuffSample {
                t: now,
                id: id.clone(),
                x: point.x,
                y: point.y,
                radius: self
                    .map_info
                    .world_distance_to_minimap(zone.radius.unwrap_or(0.0), MINIMAP_SIZE)
                    / MINIMAP_SIZE as f32,
                active: zone.is_active,
                activation_at: self.buff_activation_at.get(&id).copied(),
                team_id: (zone.team_id >= 0).then(|| zone.team_id.to_string()),
                marker_name,
            };
            let changed = self.last_buffs.get(&id).is_none_or(|last| {
                let mut comparable = sample.clone();
                comparable.t = last.t;
                *last != comparable
            });
            if changed {
                self.last_buffs.insert(id, sample.clone());
                self.buffs.push(sample);
            }
        }

        // Consumed powerups leave the entity stream. Preserve that exact
        // disappearance as a stepped state transition for browser playback.
        let consumed: Vec<String> = self
            .last_buffs
            .iter()
            .filter(|(id, sample)| sample.active && !current_ids.contains(*id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in consumed {
            if let Some(previous) = self.last_buffs.get(&id).cloned() {
                let sample = BuffSample {
                    t: now,
                    active: false,
                    ..previous
                };
                self.last_buffs.insert(id, sample.clone());
                self.buffs.push(sample);
            }
        }
    }

    fn collect_buff_activation_times(&mut self, packet: &Packet<'_, '_>) {
        let PacketType::PropertyUpdate(update) = &packet.payload else {
            return;
        };
        if update.property != "state"
            || update.update_cmd.levels.len() != 2
            || !matches!(
                update.update_cmd.levels.as_slice(),
                [
                    PropertyNestLevel::DictKey("drop"),
                    PropertyNestLevel::DictKey("data")
                ]
            )
        {
            return;
        }
        let UpdateAction::SetRange { values, .. } = &update.update_cmd.action else {
            return;
        };
        for value in values {
            let dictionary = match value {
                ArgValue::FixedDict(dictionary) => Some(dictionary),
                ArgValue::NullableFixedDict(Some(dictionary)) => Some(dictionary),
                _ => None,
            };
            let Some(dictionary) = dictionary else {
                continue;
            };
            let Some(zone_id) = dictionary.get("zoneId").and_then(ArgValue::as_i64) else {
                continue;
            };
            let Some(start_time) = dictionary.get("startTime").and_then(ArgValue::as_f64) else {
                continue;
            };
            self.buff_activation_at.insert(
                EntityId::from(zone_id as i32).to_string(),
                (start_time * 1_000.0).round() as i64,
            );
        }
    }

    /// `state -> drop -> picked` carries paramsId + collecting owners but no
    /// zone id; stash it for `resolve_pickups`, which joins it against the
    /// active zones once the view for this packet is available.
    fn collect_buff_pickups(&mut self, packet: &Packet<'_, '_>) {
        let PacketType::PropertyUpdate(update) = &packet.payload else {
            return;
        };
        if update.property != "state"
            || !matches!(
                update.update_cmd.levels.as_slice(),
                [
                    PropertyNestLevel::DictKey("drop"),
                    PropertyNestLevel::DictKey("picked")
                ]
            )
        {
            return;
        }
        let UpdateAction::SetRange { values, .. } = &update.update_cmd.action else {
            return;
        };
        for value in values {
            let dictionary = match value {
                ArgValue::FixedDict(dictionary) => Some(dictionary),
                ArgValue::NullableFixedDict(Some(dictionary)) => Some(dictionary),
                _ => None,
            };
            let Some(dictionary) = dictionary else {
                continue;
            };
            let Some(params_id) = dictionary.get("paramsId").and_then(ArgValue::as_i64) else {
                continue;
            };
            let Some(ArgValue::Array(owners)) = dictionary.get("owners") else {
                continue;
            };
            let owners: Vec<u32> = owners
                .iter()
                .filter_map(|owner| owner.as_i64().map(|id| id as u32))
                .collect();
            if !owners.is_empty() {
                self.pending_pickups.push((params_id, owners));
            }
        }
    }

    fn resolve_pickups(&mut self, now: i64) {
        for (params_id, owners) in std::mem::take(&mut self.pending_pickups) {
            let owner_id = EntityId::from(owners[0]).to_string();
            let owner_point = self
                .ships
                .get(&owner_id)
                .and_then(|track| track.last())
                .map(|sample| Point {
                    x: sample.x,
                    y: sample.y,
                });
            let team_id = self
                .entities
                .get(&owner_id)
                .map(|entity| entity.team_id.clone())
                .unwrap_or_default();

            // The picked zone is the active zone with this Drop param nearest
            // to the collecting ship — end it at the exact pickup moment
            // instead of waiting ~1.25 s for its EntityLeave.
            let zone_id = self
                .last_buffs
                .iter()
                .filter(|(id, sample)| {
                    sample.active && self.buff_zone_params.get(*id) == Some(&params_id)
                })
                .min_by(|(_, left), (_, right)| {
                    let rank = |sample: &BuffSample| {
                        owner_point
                            .map(|point| distance(point.x, point.y, sample.x, sample.y))
                            .unwrap_or(f32::MAX)
                    };
                    rank(left).total_cmp(&rank(right))
                })
                .map(|(id, _)| id.clone());
            if let Some(zone_id) = &zone_id
                && let Some(previous) = self.last_buffs.get(zone_id).cloned()
            {
                let sample = BuffSample {
                    t: now,
                    active: false,
                    ..previous
                };
                self.last_buffs.insert(zone_id.clone(), sample.clone());
                self.buffs.push(sample);
            }

            let marker_name = GameParamProvider::game_param_by_id(
                self.metadata,
                wows_replays::types::GameParamId::from(params_id as u64),
            )
            .and_then(|param| {
                param
                    .drop_data()
                    .and_then(|drop| drop.marker_name_active().map(str::to_string))
            });
            self.pickups.push(PickupEvent {
                t: now,
                owner_id,
                team_id,
                zone_id,
                marker_name,
            });
        }
    }

    fn collect_salvos(&mut self, view: &BattleView<'_>) {
        for active in view.active_shots() {
            let (key, salvo_id) = salvo_key(
                active.salvo.owner_id.raw(),
                active.salvo.salvo_id,
                ms(active.fired_at),
            );
            if !self.seen_salvos.insert(key) {
                continue;
            }
            let projectiles = active
                .salvo
                .shots
                .iter()
                .map(|shot| {
                    let origin = self.project_world(shot.origin);
                    let target = self.project_world(shot.target);
                    // Replay world distances use BigWorld units (30 metres).
                    let dx = (shot.target.x - shot.origin.x) as f64;
                    let dz = (shot.target.z - shot.origin.z) as f64;
                    let range_m = dx.hypot(dz) * 30.0;
                    let param =
                        GameParamProvider::game_param_by_id(self.metadata, active.salvo.params_id);
                    let projectile = param.as_ref().and_then(|param| param.projectile());
                    let trajectory =
                        projectile.and_then(|p| ballistics::trajectory(p, shot.pitch, range_m));
                    let flight_seconds = trajectory
                        .as_ref()
                        .and_then(|points| points.last())
                        .map(|p| p.0)
                        .unwrap_or(
                            shot.server_time_left.max(0.05) as f64 / ballistics::TIME_MULTIPLIER,
                        );
                    let path = trajectory
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(t, progress)| ShellSample {
                            t: ms(active.fired_at) + (t * 1000.0).round() as i64,
                            x: origin.x + (target.x - origin.x) * progress as f32,
                            y: origin.y + (target.y - origin.y) * progress as f32,
                        })
                        .collect();
                    ShellEvent {
                        id: shot.shot_id.to_string(),
                        origin,
                        target,
                        flight_ms: (flight_seconds.max(0.001) * 1_000.0).round() as i64,
                        speed: shot.speed,
                        path,
                        impact_recorded: false,
                        impact_target_guess_id: None,
                    }
                })
                .collect();
            let ammo_type =
                GameParamProvider::game_param_by_id(self.metadata, active.salvo.params_id)
                    .and_then(|param| {
                        param.projectile().map(|projectile| {
                            AmmoType::from_game_str(projectile.ammo_type().unwrap_or(""))
                                .display_name()
                                .to_string()
                        })
                    });
            let secondary = self
                .ship_param_ids
                .get(&active.salvo.owner_id.to_string())
                .is_some_and(|ship_id| {
                    is_secondary_ammo(self.metadata, *ship_id, active.salvo.params_id)
                });
            self.salvos.push(SalvoEvent {
                id: salvo_id,
                t: ms(active.fired_at),
                owner_id: active.salvo.owner_id.to_string(),
                ammo_type,
                secondary,
                projectiles,
            });
        }
    }

    fn collect_torpedoes(&mut self, now: i64, view: &BattleView<'_>) {
        let mut currently_active = HashSet::new();
        for active in view.active_torpedoes() {
            let torpedo = &active.torpedo;
            let key = (torpedo.owner_id.raw(), torpedo.shot_id.raw());
            currently_active.insert(key);
            let sample_clock = ms(active.updated_at);
            let direction = &torpedo.direction;
            let speed = (direction.x * direction.x + direction.z * direction.z).sqrt();
            let sample = TorpedoSample {
                t: sample_clock,
                x: self.project_world(torpedo.origin).x,
                y: self.project_world(torpedo.origin).y,
                heading_deg: normalize_degrees(direction.x.atan2(direction.z).to_degrees()),
                speed,
                armed: torpedo.armed,
            };

            if let Some(index) = self.torpedo_indexes.get(&key).copied() {
                let track = &mut self.torpedoes[index];
                if track.samples.last().is_none_or(|last| *last != sample) {
                    track.samples.push(sample);
                }
                track.ended_at = None;
            } else {
                let index = self.torpedoes.len();
                self.torpedo_indexes.insert(key, index);
                self.torpedoes.push(TorpedoTrack {
                    id: format!("{}:{}", key.0, key.1),
                    owner_id: torpedo.owner_id.to_string(),
                    launched_at: ms(active.launched_at),
                    ended_at: None,
                    samples: vec![sample],
                });
            }
        }

        for ended in self.active_torpedoes.difference(&currently_active) {
            if let Some(index) = self.torpedo_indexes.get(ended).copied() {
                self.torpedoes[index].ended_at = Some(now);
            }
        }
        self.active_torpedoes = currently_active;
    }

    fn collect_kills(&mut self, view: &BattleView<'_>) {
        let kills = view.kills();
        for kill in kills.iter().skip(self.seen_kills) {
            self.kills.push(KillEvent {
                t: ms(kill.clock),
                killer_id: kill.killer.map_or_else(|| "0".to_string(), |id| id.to_string()),
                victim_id: kill.victim.to_string(),
                cause: kill.cause.as_ref().map_or_else(|| "Unknown".to_string(), |cause| format!("{cause:?}")),
            });
        }
        self.seen_kills = kills.len();
    }

    /// Resolved main-battery shell hits — the source that attributes HP losses
    /// to an attacker + shell type + penetration quality. Appended like kills.
    fn collect_hits(&mut self, view: &BattleView<'_>) {
        let hits = view.shot_hits();
        for hit in hits {
            // Toolkit hit records are per packet, not an accumulating log.
            // Reconcile individual shells, including terrain impacts, before
            // filtering the damage-panel events down to ship hits.
            if let Some(salvo) = &hit.salvo {
                let salvo_id = format!("{}:{}", salvo.owner_id.raw(), salvo.salvo_id);
                let target = self.project_world(hit.hit.position);
                if let Some(exported) = self
                    .salvos
                    .iter_mut()
                    .rev()
                    .find(|event| event.id == salvo_id)
                {
                    let fired_at = exported.t;
                    if let Some(shell) = exported
                        .projectiles
                        .iter_mut()
                        .find(|shell| shell.id == hit.hit.shot_id.to_string())
                    {
                        let first_impact = !shell.impact_recorded;
                        reconcile_shell_impact(shell, fired_at, ms(hit.clock), target);
                        if first_impact && shell.impact_recorded && matches!(hit.hit.hit_type.collision.known(), Some(CollisionType::HitEntity | CollisionType::HitEntityBB)) {
                            shell.impact_target_guess_id = Some(hit.victim_entity_id.to_string());
                        }
                    }
                }
            }
            // Only shells that actually struck a ship (not water/ground splashes).
            let collision_hits_ship = matches!(
                hit.hit.hit_type.collision.known(),
                Some(CollisionType::HitEntity | CollisionType::HitEntityBB)
            );
            let Some(quality) = shell_hit_quality(hit.hit.hit_type.shell_hit.known()) else {
                continue;
            };
            if !collision_hits_ship {
                continue;
            }
            let victim_id = hit.victim_entity_id.to_string();
            let attacker_id = hit.hit.owner_id.to_string();
            let ammo_type = hit.salvo.as_ref().and_then(|salvo| {
                GameParamProvider::game_param_by_id(self.metadata, salvo.params_id).and_then(
                    |param| {
                        param.projectile().map(|projectile| {
                            AmmoType::from_game_str(projectile.ammo_type().unwrap_or(""))
                                .display_name()
                                .to_string()
                        })
                    },
                )
            });
            self.hits.push(HitEvent {
                t: ms(hit.clock),
                attacker_id,
                victim_id,
                ammo_type,
                quality: quality.to_string(),
            });
        }
    }

    fn collect_smoke(&mut self, now: i64, view: &BattleView<'_>) {
        let screens = view.smoke_screens();
        let current_ids: HashSet<String> = screens.keys().map(ToString::to_string).collect();

        for (entity_id, screen) in screens {
            let id = format!("smoke:{entity_id}");
            let sample = SmokeSample {
                t: now,
                id: id.clone(),
                active: true,
                radius: self
                    .map_info
                    .world_distance_to_minimap(screen.radius.map_or(0.0, |r| r.value()), MINIMAP_SIZE)
                    / MINIMAP_SIZE as f32,
                points: screen
                    .points
                    .iter()
                    .map(|point| self.project_world(*point))
                    .collect(),
            };
            let changed = self.last_smoke.get(&id).is_none_or(|last| {
                let mut comparable = sample.clone();
                comparable.t = last.t;
                *last != comparable
            });
            if changed {
                self.last_smoke.insert(id, sample.clone());
                self.smoke.push(sample);
            }
        }

        // A dissipated screen's entity leaves the stream; preserve that exact
        // moment as the stepped inactive transition.
        let dissipated: Vec<String> = self
            .last_smoke
            .iter()
            .filter(|(id, sample)| {
                sample.active && !current_ids.contains(id.trim_start_matches("smoke:"))
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in dissipated {
            if let Some(previous) = self.last_smoke.get(&id).cloned() {
                let sample = SmokeSample {
                    t: now,
                    active: false,
                    ..previous
                };
                self.last_smoke.insert(id, sample.clone());
                self.smoke.push(sample);
            }
        }
    }

    fn collect_planes(&mut self, now: i64, view: &BattleView<'_>) {
        let active = view.active_planes();

        // Squadron ids are reused by the game once a squadron is removed, so
        // each reappearance becomes its own scene-side generation.
        let gone: Vec<u64> = self
            .active_plane_scene_ids
            .keys()
            .filter(|raw| !active.contains_key(&wows_replays::types::PlaneId::from(**raw)))
            .copied()
            .collect();
        for raw in gone {
            if let Some(scene_id) = self.active_plane_scene_ids.remove(&raw)
                && let Some(previous) = self.last_planes.get(&scene_id).cloned()
                && previous.active
            {
                let sample = PlaneSample {
                    t: now,
                    active: false,
                    ..previous
                };
                self.last_planes.insert(scene_id, sample.clone());
                self.planes.push(sample);
            }
        }

        for (plane_id, plane) in active {
            let raw = plane_id.raw();
            let scene_id = match self.active_plane_scene_ids.get(&raw) {
                Some(existing) => existing.clone(),
                None => {
                    let generation = self.plane_generations.entry(raw).or_insert(0);
                    *generation += 1;
                    let scene_id = format!("plane:{plane_id}:{generation}");
                    self.active_plane_scene_ids.insert(raw, scene_id.clone());
                    let icon = self.plane_icon(plane.params_id);
                    self.plane_descriptors.insert(
                        scene_id.clone(),
                        PlaneDescriptor {
                            id: scene_id.clone(),
                            owner_id: plane.plane_id.owner_id().to_string(),
                            team_id: plane.team_id.to_string(),
                            kind: icon.kind,
                            category: icon.category,
                            icon_dir: icon.icon_dir,
                            icon_base: icon.icon_base,
                        },
                    );
                    scene_id
                }
            };

            let point = self.project_world(plane.position.to_world_pos());
            let sample = PlaneSample {
                t: now,
                id: scene_id.clone(),
                x: point.x,
                y: point.y,
                active: true,
            };
            let changed = self.last_planes.get(&scene_id).is_none_or(|last| {
                let mut comparable = sample.clone();
                comparable.t = last.t;
                *last != comparable
            });
            if changed {
                self.last_planes.insert(scene_id, sample.clone());
                self.planes.push(sample);
            }
        }
    }

    /// Resolve a squadron's display kind/category plus the game minimap icon
    /// (subdirectory + base name), mirroring the minimap renderer so we point
    /// at the real squadron assets instead of a hand-drawn silhouette.
    fn plane_icon(&self, params_id: wows_replays::types::GameParamId) -> PlaneIcon {
        let Some(param) = GameParamProvider::game_param_by_id(self.metadata, params_id) else {
            return PlaneIcon::default();
        };
        let species = param
            .species()
            .and_then(|recognized| recognized.known().cloned());
        let aircraft = param.aircraft();
        let ammo_type = aircraft.and_then(|a| a.ammo_type()).unwrap_or("");
        let category = aircraft
            .map(|a| a.effective_category(species.as_ref()))
            .unwrap_or(PlaneCategory::Consumable);
        let icon_dir = match category {
            PlaneCategory::Airsupport => "airsupport",
            PlaneCategory::Consumable => "consumables",
            PlaneCategory::Controllable => "controllable",
        };
        let is_consumable = matches!(category, PlaneCategory::Consumable);
        let icon_base = species
            .as_ref()
            .map(|sp| plane_icon_base(*sp, is_consumable, ammo_type));
        PlaneIcon {
            kind: species
                .as_ref()
                .map(|v| format!("{v:?}").to_ascii_lowercase()),
            category: Some(format!("{category:?}").to_ascii_lowercase()),
            icon_dir: icon_base.as_ref().map(|_| icon_dir.to_string()),
            icon_base,
        }
    }

    fn collect_wards(&mut self, now: i64, view: &BattleView<'_>) {
        let active = view.active_wards();

        for (plane_id, ward) in &active {
            let raw = plane_id.raw();
            if self.ward_indexes.contains_key(&raw) {
                continue;
            }
            let point = self.project_world(ward.position);
            self.ward_indexes.insert(raw, self.wards.len());
            self.wards.push(WardRecord {
                id: format!("ward:{plane_id}"),
                owner_id: ward.owner_id.to_string(),
                x: point.x,
                y: point.y,
                radius: self
                    .map_info
                    .world_distance_to_minimap(ward.radius.value(), MINIMAP_SIZE)
                    / MINIMAP_SIZE as f32,
                added_at: now,
                removed_at: None,
            });
        }

        let removed: Vec<u64> = self
            .ward_indexes
            .keys()
            .filter(|raw| !active.contains_key(&wows_replays::types::PlaneId::from(**raw)))
            .copied()
            .collect();
        for raw in removed {
            if let Some(index) = self.ward_indexes.remove(&raw)
                && self.wards[index].removed_at.is_none()
            {
                self.wards[index].removed_at = Some(now);
            }
        }
    }

    fn collect_consumables(&mut self, view: &BattleView<'_>) {
        for (entity_id, activations) in view.active_consumables() {
            for activation in activations {
                let name = match activation.consumable.known() {
                    Some(consumable) => format!("{consumable:?}"),
                    None => activation
                        .consumable
                        .unknown()
                        .cloned()
                        .unwrap_or_else(|| "Unknown".to_string()),
                };
                let activated_ms = ms(activation.activated_at);
                if !self
                    .seen_consumables
                    .insert((entity_id.raw(), name.clone(), activated_ms))
                {
                    continue;
                }
                self.consumables.push(ConsumableEvent {
                    t: activated_ms,
                    ship_id: entity_id.to_string(),
                    name,
                    duration_ms: (activation.duration.map_or(0.0, |s| f64::from(s.value())) * 1_000.0).round() as i64,
                    visual: activation.consumable.known().and_then(|kind| consumables::resolve(self.metadata, view, entity_id, *kind, self.version, &self.map_info)),
                });
            }
        }
    }

    fn collect_chat(&mut self, view: &BattleView<'_>) {
        let messages = view.game_chat();
        for message in messages.iter().skip(self.seen_chat) {
            let sender_id = self
                .entities
                .values()
                .find(|entity| entity.player_name == message.sender_name)
                .map(|entity| entity.id.clone())
                .unwrap_or_default();
            self.chat.push(ChatEvent {
                t: ms(message.clock),
                sender_id,
                sender_name: message.sender_name.clone(),
                channel: chat_channel_name(&message.channel),
                message: message.message.clone(),
            });
        }
        self.seen_chat = messages.len();
    }

    fn project_world(&self, position: WorldPos) -> Point {
        let point = self.map_info.world_to_minimap(position, MINIMAP_SIZE);
        Point {
            x: point.x / MINIMAP_SIZE as f32,
            y: point.y / MINIMAP_SIZE as f32,
        }
    }

    fn project_minimap(&self, position: &wows_replays::types::NormalizedPos) -> Point {
        let point = self.map_info.normalized_to_minimap(position, MINIMAP_SIZE);
        Point {
            x: point.x / MINIMAP_SIZE as f32,
            y: point.y / MINIMAP_SIZE as f32,
        }
    }

    fn normalize_times(&mut self, start: i64) {
        for track in self.ships.values_mut() {
            normalize_step_vec(track, start, |sample| &mut sample.t);
        }
        normalize_step_vec(&mut self.scores, start, |sample| &mut sample.t);
        normalize_step_vec(&mut self.owner_stats, start, |sample| &mut sample.t);
        normalize_caps(&mut self.caps, start);
        normalize_buffs(&mut self.buffs, start);
        normalize_vec(&mut self.salvos, start, |sample| &mut sample.t);
        for salvo in &mut self.salvos {
            for shell in &mut salvo.projectiles {
                for sample in &mut shell.path {
                    sample.t = (sample.t - start).max(0);
                }
            }
        }
        normalize_vec(&mut self.kills, start, |sample| &mut sample.t);
        normalize_vec(&mut self.hits, start, |sample| &mut sample.t);
        normalize_grouped(
            &mut self.smoke,
            start,
            |sample| sample.id.clone(),
            |sample| &mut sample.t,
        );
        normalize_grouped(
            &mut self.planes,
            start,
            |sample| sample.id.clone(),
            |sample| &mut sample.t,
        );
        self.wards.retain_mut(|ward| {
            if ward.removed_at.is_some_and(|removed| removed <= start) {
                return false;
            }
            ward.added_at = (ward.added_at - start).max(0);
            ward.removed_at = ward.removed_at.map(|removed| (removed - start).max(0));
            true
        });
        normalize_vec(&mut self.consumables, start, |event| &mut event.t);
        normalize_vec(&mut self.pickups, start, |event| &mut event.t);
        // Countdown banter is part of the battle record: clamp instead of drop.
        for message in &mut self.chat {
            message.t = (message.t - start).max(0);
        }
        self.torpedoes.retain_mut(|track| {
            if track.launched_at < start {
                track.launched_at = 0;
            } else {
                track.launched_at -= start;
            }
            track.ended_at = track.ended_at.map(|ended| (ended - start).max(0));
            normalize_vec(&mut track.samples, start, |sample| &mut sample.t);
            !track.samples.is_empty()
        });
    }
}

impl WorldScanCollector for SceneCollector<'_> {
    fn observe(&mut self, packet: &Packet<'_, '_>, _prev_clock: GameClock, view: &BattleView<'_>) {
        self.collect_buff_activation_times(packet);
        self.collect_buff_pickups(packet);
        self.observe_view(packet, view);
    }

    fn finish(&mut self, view: &BattleView<'_>) {
        self.winning_team = view.winning_team();
        self.battle_start_ms = view.battle_start_clock().map(ms).or(self.battle_start_ms);
        self.battle_end_ms = view.battle_end_clock().map(ms).or(self.battle_end_ms);
    }
}

/// Decode a finalized `.wowsreplay` into the TFD battle-scene JSON, fully
/// self-contained (map image and Arms Race powerup icons inlined as data URLs).
/// `game_dir` is the World of Warships installation directory; the client build
/// recorded in the replay must be present there. Runs entirely in-process — no
/// temp files, no subprocess.
fn replay_outcome(winner: Option<i8>, owner_team: Option<&str>) -> Option<&'static str> {
    match winner {
        Some(-1) => Some("draw"),
        Some(team) if team >= 0 => {
            let owner = owner_team?.parse::<i8>().ok()?;
            Some(if team == owner { "victory" } else { "defeat" })
        }
        _ => None,
    }
}

/// `constants` is the bundled per-version constants; `None` keeps the toolkit's
/// built-in (version-gated) maps, which is correct for replays up to 15.9.
pub fn export_scene_json(
    game_dir: &Path,
    replay_path: &Path,
    constants: Option<&constants::ConstantsSet>,
) -> Result<String> {
    let replay_bytes = fs::read(replay_path)
        .with_context(|| format!("reading replay {}", replay_path.display()))?;
    let source_sha256 = hex::encode(Sha256::digest(&replay_bytes));
    let replay = ReplayFile::from_bytes(&replay_bytes)
        .map_err(|error| anyhow!("parsing replay: {error:?}"))?;
    let version = Version::from_client_exe(&replay.meta.clientVersionFromExe);

    let resources = game_data::load_game_resources(game_dir, &version)
        .map_err(|error| anyhow!("loading game resources: {error}"))?;
    let vfs = resources.vfs;
    let game_params = GameMetadataProvider::from_vfs(&vfs)
        .map_err(|error| anyhow!("loading GameParams: {error:?}"))?;
    if let Some(build) = version.build_number() {
        let translations = game_data::translations_path(game_dir, build);
        if let Ok(file) = File::open(&translations)
            && let Ok(catalog) = gettext::Catalog::parse(file)
        {
            game_params.set_translations(catalog);
        }
    }
    let overrides = constants
        .and_then(|set| set.scene_overrides(Some((version.major, version.minor))));
    // Without overrides keep the plain `from_vfs` recipe (today's behavior for
    // every replay the toolkit's built-in maps cover).
    let constants = match overrides.as_ref() {
        Some(_) => GameConstants::for_build(Some(&vfs), overrides.as_ref(), Some(version)),
        None => GameConstants::from_vfs(&vfs),
    };

    let map_info =
        load_map_info(&replay.meta.mapName, &vfs).unwrap_or(MapInfo { space_size: 48_000 });
    // The scene is always self-contained: the map is inlined as a data URL so
    // the bridge serves the entire scene from a single response.
    let map_file = match load_map_image(&replay.meta.mapName, &vfs) {
        Some(image) => {
            let mut png_bytes: Vec<u8> = Vec::new();
            image::DynamicImage::ImageRgb8(image)
                .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
                .context("encoding map image as PNG")?;
            Some(format!(
                "data:image/png;base64,{}",
                BASE64.encode(png_bytes)
            ))
        }
        None => None,
    };
    let powerup_icon_images = load_powerup_icons(&vfs, 96, Some(&version));

    let ribbon_images = load_ribbon_icons(&vfs, GuiAssetDir::Ribbons, Some(&version));
    let subribbon_images = load_ribbon_icons(&vfs, GuiAssetDir::SubRibbons, Some(&version));
    let mut collector = SceneCollector::new(map_info.clone(), &game_params, version);
    scan_replay_world(
        &replay.meta,
        &game_params,
        &constants,
        version,
        &replay,
        &mut [&mut collector],
    );

    // Completeness uses the SAME BattleResults signal as the picker list (see
    // `recording_complete`) so the title and the picker can never disagree. The
    // scan's own `battle_end_ms` is a less reliable proxy (it can miss a decoded
    // `onBattleEnd` even when results were received), so it is not used here.
    let complete = recording_complete(replay.packet_data(), &replay.meta.clientVersionFromExe);
    let battle_start = collector.battle_start_ms.unwrap_or(0);
    let battle_end = collector.battle_end_ms.unwrap_or(collector.last_clock_ms);
    let duration_ms = (battle_end - battle_start).max(0);
    collector.normalize_times(battle_start);
    // Modern live ribbon updates can contain only hit outcomes. Include the
    // toolkit's original aggregate icon even when no aggregate counter arrived;
    // the player can then present the main hit total without showing subribbons.
    let main_ribbon_key = Ribbon::MainCaliber.translation_key().unwrap();
    collector.ribbon_definitions.entry(main_ribbon_key.into()).or_insert_with(|| {
        let translated = wowsunpack::game_params::translations::translate_ribbon(
            main_ribbon_key, &game_params as &dyn ResourceLoader,
        );
        RibbonDescriptor {
            label: translated.as_ref().map(|value| value.display_name.clone()).unwrap_or_else(|| "Main battery hits".into()),
            icon_key: translated.map(|value| value.icon_key).unwrap_or_else(|| main_ribbon_key.to_lowercase()),
            is_subribbon: false,
            image_url: None,
        }
    });
    for definition in collector.ribbon_definitions.values_mut() {
        // Match the toolkit drawing code: translations use ribbon_* keys,
        // while the sub-ribbon directory uses subribbon_* filenames.
        let sub_key = format!("sub{}", definition.icon_key);
        let image = if definition.is_subribbon {
            subribbon_images.get(&sub_key).or_else(|| ribbon_images.get(&definition.icon_key))
        } else {
            ribbon_images.get(&definition.icon_key).or_else(|| subribbon_images.get(&sub_key))
        };
        if let Some(image) = image {
            let mut bytes = Vec::new();
            image.write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)?;
            definition.image_url = Some(format!("data:image/png;base64,{}", BASE64.encode(bytes)));
        }
    }
    let powerup_icons = powerup_icons_inline(&collector.buffs, &powerup_icon_images)?;

    let mut entities: Vec<EntityDescriptor> = collector.entities.values().cloned().collect();
    let division_labels = replay_division_labels(&replay, &game_params, &constants, version);
    for entity in &mut entities {
        entity.division_label = entity
            .division_id
            .as_deref()
            .and_then(|id| id.parse::<i64>().ok())
            .and_then(|id| division_labels.get(&id).copied());
    }
    let self_entity = entities
        .iter()
        .find(|entity| entity.relation == "self")
        .or_else(|| entities.first());
    let perspective = Perspective {
        player_name: self_entity
            .map(|entity| entity.player_name.clone())
            .unwrap_or_else(|| replay.meta.playerName.clone()),
        team_id: self_entity
            .map(|entity| entity.team_id.clone())
            .unwrap_or_default(),
        entity_id: self_entity
            .map(|entity| entity.id.clone())
            .unwrap_or_default(),
    };
    let owner_silhouette = self_entity
        .and_then(|entity| GuiAsset::ShipSilhouette(&entity.ship_code).read(&vfs, Some(&version)))
        .map(|bytes| format!("data:image/png;base64,{}", BASE64.encode(bytes)));
    let teams = build_teams(&entities);
    let outcome = replay_outcome(collector.winning_team, self_entity.filter(|entity| entity.relation == "self").map(|entity| entity.team_id.as_str()));
    // Bot names are catalog keys. Resolve them last: the perspective above and
    // the chat sender match during the scan keep the raw username.
    let name_catalog = newest_catalog(game_dir);
    resolve_scene_player_names(&mut entities, &mut collector.chat, |key| {
        let text = name_catalog.as_ref()?.gettext(key);
        (text != key).then(|| text.to_owned())
    });
    let id = source_sha256[..16].to_string();
    let replay_name = replay_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("replay.wowsreplay")
        .to_string();

    let scene = ReplayScene {
        schema: "tfd-replay-scene",
        version: 1,
        replay: ReplayInfo {
            id,
            arena_unique_id: collector.arena_unique_id,
            name: replay_name,
            source_sha256,
            game_build: replay.meta.clientVersionFromExe.clone(),
            game_version_short: short_game_version(&replay.meta.clientVersionFromExe),
            battle_type: replay.meta.matchGroup.clone(),
            date_time: (!replay.meta.dateTime.is_empty()).then(|| replay.meta.dateTime.clone()),
            complete,
            outcome,
            duration_ms,
            battle_start_ms: battle_start,
            perspective,
        },
        map: MapDescriptor {
            name: replay.meta.mapName.clone(),
            display_name: map_display_name(game_dir, &replay.meta.mapName),
            image_url: map_file,
            coordinate_space: "normalized",
            space_size: map_info.space_size,
        },
        assets: SceneAssets {
            owner_silhouette,
            powerup_icons,
            // The web player draws squadrons from its own bundled minimap-icon
            // set, so the scene carries no plane-icon assets.
            plane_icons: BTreeMap::new(),
            ribbons: collector.ribbon_definitions,
        },
        teams,
        entities,
        aviation: collector.plane_descriptors,
        wards: collector.wards,
        tracks: SceneTracks {
            ships: collector.ships,
            scores: collector.scores,
            owner_stats: collector.owner_stats,
            caps: collector.caps,
            buffs: collector.buffs,
            smoke: collector.smoke,
            planes: collector.planes,
        },
        events: SceneEvents {
            salvos: collector.salvos,
            torpedoes: collector.torpedoes,
            kills: collector.kills,
            hits: collector.hits,
            consumables: collector.consumables,
            chat: collector.chat,
            pickups: collector.pickups,
        },
        coverage: Coverage {
            mode: "single-perspective",
            honest_visibility: true,
            warning: "Enemy positions and HP may be stale or absent while outside the recording client's observation.",
        },
    };

    serde_json::to_string(&scene).context("serializing scene")
}

/// Picker metadata plus the final results packet. No entity or world decode.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayMeta {
    /// Raw `matchGroup` (e.g. "pvp", "ranked", "clan"); None on very old clients.
    pub battle_type: Option<String>,
    /// Short "major.minor" client version, e.g. "15.5".
    pub game_version_short: Option<String>,
    /// WoWS map identifier (e.g. "spaces/13_OC_new_dawn").
    pub map_name: String,
    /// Raw WoWS wall-clock `dateTime`, e.g. "16.02.2026 19:05:19".
    pub date_time: String,
    /// Recording player's in-game name.
    pub player_name: String,
    /// Recording player's ship index code (e.g. "PVSB010").
    pub player_vehicle: String,
    /// Whether the recording captured the whole battle (a `BattleResults` packet
    /// is present). False when the player left before the battle finished.
    pub complete: bool,
    #[serde(skip)]
    pub header: Option<serde_json::Value>,
    #[serde(skip)]
    pub battle_results: Option<serde_json::Value>,
}

/// Read a `.wowsreplay`'s metadata plus a completeness flag — WITHOUT game
/// files. Decrypts + decompresses the packet stream and walks packet *headers*
/// only (`RawPacketIterator`, no entity specs), so it works for every replay
/// including old builds the installed game can't fully decode. Used to enrich
/// the player's replay picker (battle type, version, complete/incomplete).
pub fn read_replay_meta(replay_path: &Path) -> Result<ReplayMeta> {
    let bytes = fs::read(replay_path)
        .with_context(|| format!("reading replay {}", replay_path.display()))?;
    let replay =
        ReplayFile::from_bytes(&bytes).map_err(|error| anyhow!("parsing replay: {error:?}"))?;
    let meta = &replay.meta;
    let version = Version::from_client_exe(&meta.clientVersionFromExe);
    let mut complete = false;
    let mut battle_results = None;
    let mut offset = 0;
    let mut parser = Parser::with_version(&[], version.clone());
    for packet in RawPacketIterator::with_version(replay.packet_data(), version).map_while(Result::ok) {
        let end = offset + 12 + packet.packet_size as usize;
        if matches!(packet.packet_type, PacketTypeId::BattleResults) {
            complete = true;
            // Give the toolkit the original packet, including its header; only
            // this spec-independent packet needs payload parsing for the picker.
            let mut bytes = &replay.packet_data()[offset..end];
            if let Ok(parsed) = parser.parse_packet(&mut bytes) {
                if let PacketType::BattleResults(json) = parsed.payload {
                    if let Ok(value) = serde_json::from_str(json) {
                        battle_results = Some(value);
                    }
                }
            }
        }
        offset = end;
    }
    Ok(ReplayMeta {
        battle_type: meta.matchGroup.clone(),
        game_version_short: short_game_version(&meta.clientVersionFromExe),
        map_name: meta.mapName.clone(),
        date_time: meta.dateTime.clone(),
        player_name: meta.playerName.clone(),
        player_vehicle: meta.playerVehicle.clone(),
        complete,
        header: serde_json::to_value(meta).ok(),
        battle_results,
    })
}

/// Catalog key of a ship: `IDS_<index>` where the index is the part of a
/// `playerVehicle` / replay file name before the first `-` or `_`.
fn ship_catalog_key(player_vehicle: &str) -> Option<String> {
    let index = player_vehicle.split(['-', '_']).next()?.to_ascii_uppercase();
    if index.is_empty() || !index.bytes().all(|c| c.is_ascii_alphanumeric()) { return None; }
    Some(format!("IDS_{index}"))
}

/// Catalog key of a map: `IDS_SPACES/<name without "spaces/", uppercased>`
/// (the key wows-toolkit's `translate_map_name` builds).
fn map_catalog_key(map_name: &str) -> Option<String> {
    let name = map_name.strip_prefix("spaces/").unwrap_or(map_name).trim();
    if name.is_empty() { return None; }
    Some(format!("IDS_SPACES/{}", name.to_ascii_uppercase()))
}

/// The parsed English catalog (`global.mo`) of one installed build. Cached by
/// file metadata so an installed game update refreshes names automatically.
fn cached_catalog(path: std::path::PathBuf) -> Option<std::sync::Arc<gettext::Catalog>> {
    use std::sync::{Arc, Mutex, OnceLock};
    type CatalogCache = HashMap<std::path::PathBuf, (std::time::SystemTime, u64, Arc<gettext::Catalog>)>;
    static CACHE: OnceLock<Mutex<CatalogCache>> = OnceLock::new();
    let stat = fs::metadata(&path).ok()?;
    let modified = stat.modified().ok()?;
    let mut cache = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock().ok()?;
    match cache.get(&path) {
        Some((mtime, size, catalog)) if *mtime == modified && *size == stat.len() => Some(Arc::clone(catalog)),
        _ => {
            let file = File::open(&path).ok()?;
            let catalog = Arc::new(gettext::Catalog::parse(file).ok()?);
            cache.insert(path, (modified, stat.len(), Arc::clone(&catalog)));
            Some(catalog)
        }
    }
}

/// Catalogs of the installed builds, newest first (unreadable ones skipped).
fn catalogs_newest_first(game_dir: &Path) -> impl Iterator<Item = std::sync::Arc<gettext::Catalog>> {
    let builds = game_data::list_available_builds(game_dir).unwrap_or_default();
    let game_dir = game_dir.to_path_buf();
    builds
        .into_iter()
        .rev()
        .filter_map(move |build| cached_catalog(game_data::translations_path(&game_dir, build)))
}

/// The newest installed client's English catalog. Fetch it once, then look up
/// many keys in memory.
fn newest_catalog(game_dir: &Path) -> Option<std::sync::Arc<gettext::Catalog>> {
    catalogs_newest_first(game_dir).next()
}

/// Look `key` up in the newest installed client's English catalog, falling
/// back to older installed builds when the newest has no entry.
fn catalog_text(game_dir: &Path, key: &str) -> Option<String> {
    catalogs_newest_first(game_dir).find_map(|catalog| {
        let name = catalog.gettext(key);
        (name != key && !name.trim().is_empty()).then(|| name.to_owned())
    })
}

/// Resolve the stable ship index with the game's own display-name catalog.
/// This needs only global.mo, not GameParams or a full replay decode.
pub fn ship_display_name(game_dir: &Path, player_vehicle: &str) -> Option<String> {
    catalog_text(game_dir, &ship_catalog_key(player_vehicle)?)
}

/// Official English map name (e.g. `spaces/22_tierra_del_fuego` -> "Land of Fire")
/// from the same catalog. None when the key or the catalog is missing.
pub fn map_display_name(game_dir: &Path, map_name: &str) -> Option<String> {
    catalog_text(game_dir, &map_catalog_key(map_name)?)
}

/// Most catalog keys tried for one achievement code.
const ACHIEVEMENT_CANDIDATE_CAP: usize = 64;

/// Candidate catalog keys for an achievement code such as `PCH020_ATBACaliber`.
/// The part after the `PCHnnn_` prefix is upper-cased. WG is inconsistent about
/// `_` at camel-case boundaries (`InstantKill` -> `INSTANT_KILL`, but
/// `ClassDestroy_Squad` -> `CLASSDESTROY_SQUAD`), so each lower->upper and
/// acronym->word boundary gets a `_` or not. Existing `_` stay. At most
/// `ACHIEVEMENT_CANDIDATE_CAP` keys, none-inserted first. Empty for a code
/// without the prefix (e.g. a numeric id).
fn achievement_catalog_keys(code: &str) -> Vec<String> {
    let Some(rest) = code.strip_prefix("PCH") else { return Vec::new() };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let Some(name) = rest[digits..].strip_prefix('_') else { return Vec::new() };
    if digits == 0 || name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Vec::new();
    }
    let chars: Vec<char> = name.chars().collect();
    // Positions in `name` where a `_` may be inserted before the character.
    let boundaries: Vec<usize> = (1..chars.len())
        .filter(|&i| {
            let (prev, cur) = (chars[i - 1], chars[i]);
            cur.is_ascii_uppercase()
                && (prev.is_ascii_lowercase()
                    || (prev.is_ascii_uppercase() && chars.get(i + 1).is_some_and(char::is_ascii_lowercase)))
        })
        .collect();
    let combos = if boundaries.len() >= 6 { ACHIEVEMENT_CANDIDATE_CAP } else { 1usize << boundaries.len() };
    (0..combos.min(ACHIEVEMENT_CANDIDATE_CAP))
        .map(|mask| {
            let mut key = String::from("IDS_ACHIEVEMENT_");
            for (i, c) in chars.iter().enumerate() {
                if boundaries.iter().position(|&b| b == i).is_some_and(|bit| mask >> bit & 1 == 1) {
                    key.push('_');
                }
                key.push(c.to_ascii_uppercase());
            }
            key
        })
        .collect()
}

/// Official English medal name for a WG achievement code: the first candidate
/// key `lookup` resolves. Pure, so tests can pass a plain map.
pub fn resolve_achievement_name(code: &str, lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    achievement_catalog_keys(code).iter().find_map(|key| lookup(key))
}

/// Official English medal names for many achievement codes. The catalog is
/// fetched once for the whole batch. Codes without a catalog entry are absent.
pub fn achievement_display_names<'a>(
    game_dir: &Path,
    codes: impl IntoIterator<Item = &'a str>,
) -> HashMap<String, String> {
    let Some(catalog) = newest_catalog(game_dir) else { return HashMap::new() };
    codes
        .into_iter()
        .filter_map(|code| {
            let name = resolve_achievement_name(code, |key| {
                let text = catalog.gettext(key);
                (text != key && !text.trim().is_empty()).then(|| text.to_owned())
            })?;
            Some((code.to_owned(), name))
        })
        .collect()
}

/// Official English medal name for one achievement code (see
/// `achievement_display_names` for a whole battle).
pub fn achievement_display_name(game_dir: &Path, code: &str) -> Option<String> {
    achievement_display_names(game_dir, [code]).remove(code)
}

/// Whether `name` is a whole catalog key such as `IDS_OP_14_ENEMY_WAVE_14`.
fn is_catalog_key(name: &str) -> bool {
    name.strip_prefix("IDS_").is_some_and(|rest| {
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    })
}

/// Display name for a player. Operations and Co-op bots carry a raw catalog
/// key (`IDS_OP_14_ENEMY_WAVE_14`) instead of a name; resolve those through
/// `lookup`. Any other name, and any key `lookup` does not know, stays as is.
/// Pure, so tests can pass a plain map.
fn resolve_player_name(name: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    if is_catalog_key(name)
        && let Some(resolved) = lookup(name).filter(|text| !text.trim().is_empty())
    {
        return resolved;
    }
    name.to_owned()
}

/// Replace bot catalog keys with game names in the scene's displayed player
/// names (entities and chat sender names). Runs after the scan, so the chat
/// sender match against the raw username has already happened.
fn resolve_scene_player_names(
    entities: &mut [EntityDescriptor],
    chat: &mut [ChatEvent],
    lookup: impl Fn(&str) -> Option<String>,
) {
    for entity in entities {
        entity.player_name = resolve_player_name(&entity.player_name, &lookup);
    }
    for event in chat {
        event.sender_name = resolve_player_name(&event.sender_name, &lookup);
    }
}

/// Whether the replay captured the battle's end: a `BattleResults` (0x22)
/// packet is present. Absent means the recording stopped early — the player
/// left before the battle finished. Walks packet *headers* only
/// (`RawPacketIterator`, no entity specs / game files / payload decode), so it
/// is cheap and works for any client build. The scene decode and the picker
/// list both use this ONE signal so a replay is never "complete" in one place
/// and "incomplete" in the other.
fn recording_complete(packet_data: &[u8], client_version_from_exe: &str) -> bool {
    let version = Version::from_client_exe(client_version_from_exe);
    RawPacketIterator::with_version(packet_data, version)
        .filter_map(Result::ok)
        .any(|packet| matches!(packet.packet_type, PacketTypeId::BattleResults))
}

/// "15,5,0,11966999" (WoWS `clientVersionFromExe`) → "15.5". Returns None when
/// the string has no two leading numeric components.
fn short_game_version(client_version_from_exe: &str) -> Option<String> {
    let mut parts = client_version_from_exe
        .split([',', '.'])
        .map(str::trim)
        .filter(|part| !part.is_empty());
    let major = parts.next()?;
    let minor = parts.next()?;
    (major.bytes().all(|b| b.is_ascii_digit()) && minor.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!("{major}.{minor}"))
}

#[derive(Default)]
struct PlaneIcon {
    kind: Option<String>,
    category: Option<String>,
    icon_dir: Option<String>,
    icon_base: Option<String>,
}

/// Minimal snake_case matching the renderer's `convert_case::Case::Snake` for
/// the ammo strings we feed it (e.g. `AP` → `ap`, `SeaMine` → `sea_mine`).
fn snake_case(input: &str) -> String {
    let mut out = String::new();
    let mut prev_is_lower_or_digit = false;
    for ch in input.chars() {
        if ch.is_ascii_uppercase() {
            if prev_is_lower_or_digit {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
            prev_is_lower_or_digit = false;
        } else if matches!(ch, '_' | '-' | ' ') {
            out.push('_');
            prev_is_lower_or_digit = false;
        } else {
            out.push(ch);
            prev_is_lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        }
    }
    out
}

/// Port of the minimap renderer's `species_to_icon_base` so exported squadron
/// descriptors reference the same game icon files.
fn plane_icon_base(species: Species, is_consumable: bool, ammo_type: &str) -> String {
    let snake = snake_case(ammo_type);
    let ammo = match snake.as_str() {
        "sea_mine" => "mine",
        "depthcharge" => "depth_charge",
        other => other,
    };
    if is_consumable {
        match species {
            Species::Dive if !ammo.is_empty() => format!("bomber_{ammo}"),
            Species::Dive => "bomber".to_string(),
            Species::Fighter => "fighter".to_string(),
            Species::Scout => "scout".to_string(),
            other => snake_case(&format!("{other:?}")),
        }
    } else {
        match species {
            Species::Fighter if !ammo.is_empty() => format!("fighter_{ammo}"),
            Species::Fighter => "fighter".to_string(),
            Species::Dive if !ammo.is_empty() => format!("bomber_{ammo}"),
            Species::Dive => "bomber".to_string(),
            Species::Bomber if ammo == "torpedo_deepwater" => "torpedo_deepwater".to_string(),
            Species::Bomber => "torpedo_regular".to_string(),
            Species::Skip if !ammo.is_empty() => format!("skip_{ammo}"),
            Species::Skip => "skip".to_string(),
            Species::Airship | Species::Auxiliary => "auxiliary".to_string(),
            _ if !ammo.is_empty() => format!("fighter_{ammo}"),
            _ => "fighter".to_string(),
        }
    }
}

/// Encode the Arms Race powerup icons this battle actually used as inline
/// `data:image/png;base64,...` URLs, keeping the scene JSON self-contained.
fn powerup_icons_inline(
    samples: &[BuffSample],
    available: &HashMap<String, image::RgbaImage>,
) -> Result<BTreeMap<String, String>> {
    let mut used: BTreeSet<String> = samples
        .iter()
        .filter_map(|sample| sample.marker_name.clone())
        .collect();
    let active_variants: Vec<String> = used
        .iter()
        .filter_map(|marker| {
            marker
                .strip_suffix("_inactive")
                .map(|base| format!("{base}_active"))
        })
        .collect();
    used.extend(active_variants);

    let mut exported = BTreeMap::new();
    for marker_name in used {
        let Some(image) = available.get(&marker_name) else {
            continue;
        };
        let mut png_bytes: Vec<u8> = Vec::new();
        image::DynamicImage::ImageRgba8(image.clone())
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .with_context(|| format!("encoding powerup icon {marker_name} as PNG"))?;
        exported.insert(
            marker_name,
            format!("data:image/png;base64,{}", BASE64.encode(png_bytes)),
        );
    }
    Ok(exported)
}

// Preserve the arena's player order: the first distinct division is A, then B,
// across both teams. Verified against the supplied Lenin and Bismarck screenshots;
// sorting IDs or restarting per team disagrees with those rosters.
// The BattleView player HashMap loses this ordering, so decode just the initial
// arena packet with the toolkit (no custom packet/pickle parsing).
fn replay_division_labels(
    replay: &ReplayFile,
    params: &impl ResourceLoader,
    constants: &GameConstants,
    version: Version,
) -> BTreeMap<i64, char> {
    let decoder = PacketDecoder::builder()
        .version(version)
        .battle_constants(constants.battle())
        .common_constants(constants.common())
        .ships_constants(constants.ships())
        .build();
    let mut parser = Parser::with_version(params.entity_specs(), version);
    let mut remaining = replay.packet_data();
    while let Ok(packet) = parser.parse_packet(&mut remaining) {
        let decoded = decoder.decode(&packet);
        if let DecodedPacketPayload::OnArenaStateReceived { player_states, .. } = decoded.payload {
            let ids: Vec<_> = player_states
                .iter()
                .map(|player| player.division_id().to_string())
                .collect();
            return battle_division_labels(ids.iter().map(String::as_str));
        }
    }
    // Missing arena data means unknown labels, not a guessed ordering.
    BTreeMap::new()
}

fn battle_division_labels<'a>(ids: impl Iterator<Item = &'a str>) -> BTreeMap<i64, char> {
    let mut labels = BTreeMap::new();
    let mut alphabet = 'A'..='Z';
    for id in ids
        .filter_map(|id| id.parse::<i64>().ok())
        .filter(|id| *id > 0)
    {
        if let std::collections::btree_map::Entry::Vacant(entry) = labels.entry(id)
            && let Some(letter) = alphabet.next()
        {
            entry.insert(letter);
        }
    }
    labels
}

#[cfg(test)]
mod division_tests {
    use super::battle_division_labels;

    #[test]
    fn screenshot_divisions_share_one_battle_wide_alphabet() {
        // Arena order, including repeated members of the same division.
        let labels = battle_division_labels(
            [
                "806560137",
                "806560137",
                "806624848",
                "806560137",
                "806624848",
            ]
            .into_iter(),
        );
        assert_eq!(labels.get(&806560137), Some(&'A'));
        assert_eq!(labels.get(&806624848), Some(&'B'));
        assert_eq!(labels.len(), 2);
    }

    #[test]
    fn labels_preserve_arena_order_and_ignore_non_divisions() {
        let labels = battle_division_labels(["10", "2", "0", "-1", "invalid"].into_iter());
        assert_eq!(
            labels.into_iter().collect::<Vec<_>>(),
            vec![(2, 'B'), (10, 'A')]
        );
    }

    #[test]
    fn lenin_screenshot_letters_match_all_four_divisions() {
        let labels = battle_division_labels(
            [
                "806560137",
                "806560137",
                "806560279",
                "806501158",
                "806560137",
                "806501158",
                "806560279",
                "806445221",
                "806445221",
                "806560279",
                "806445221",
            ]
            .into_iter(),
        );
        for (id, letter) in [
            (806560137, 'A'),
            (806560279, 'B'),
            (806501158, 'C'),
            (806445221, 'D'),
        ] {
            assert_eq!(labels.get(&id), Some(&letter));
        }
    }

    #[test]
    fn bismarck_screenshot_letters_match_all_four_divisions() {
        let labels = battle_division_labels(
            [
                "806560137",
                "806560137",
                "806594458",
                "940817706",
                "806560137",
                "806594452",
                "940817706",
                "806594458",
                "806594452",
            ]
            .into_iter(),
        );
        for (id, letter) in [
            (806560137, 'A'),
            (806594458, 'B'),
            (940817706, 'C'),
            (806594452, 'D'),
        ] {
            assert_eq!(labels.get(&id), Some(&letter));
        }
    }
}

fn arena_id_from_results(results: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(results).ok()?;
    let id = &value["arenaUniqueID"];
    id.as_u64().or_else(|| id.as_str()?.parse::<u64>().ok())
        .filter(|id| *id > 0).map(|id| id.to_string())
}

#[cfg(test)]
mod arena_identity_tests {
    use super::arena_id_from_results;

    #[test]
    fn battle_identity_preserves_u64_and_rejects_missing_or_fractional_ids() {
        assert_eq!(arena_id_from_results(r#"{"arenaUniqueID":18446744073709551615}"#).as_deref(), Some("18446744073709551615"));
        assert_eq!(arena_id_from_results(r#"{"arenaUniqueID":"9007199254740993"}"#).as_deref(), Some("9007199254740993"));
        for invalid in ["{}", r#"{"arenaUniqueID":0}"#, r#"{"arenaUniqueID":-1}"#, r#"{"arenaUniqueID":1.5}"#] {
            assert_eq!(arena_id_from_results(invalid), None);
        }
    }
}

/// Secondary fire arrives with this placeholder salvo id instead of a real one.
const PLACEHOLDER_SALVO_ID: u32 = u32::MAX;

/// Dedupe key and scene id for a salvo. Real ids keep `<owner>:<salvoId>`;
/// placeholder-id salvos add the (stable) fired time so each stays distinct.
fn salvo_key(owner: u32, salvo_id: u32, fired_ms: i64) -> ((u32, u32, i64), String) {
    if salvo_id == PLACEHOLDER_SALVO_ID {
        ((owner, salvo_id, fired_ms), format!("{owner}:{salvo_id}:{fired_ms}"))
    } else {
        ((owner, salvo_id, 0), format!("{owner}:{salvo_id}"))
    }
}

#[cfg(test)]
mod salvo_key_tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn placeholder_salvos_dedupe_by_fired_time_and_real_ids_are_unchanged() {
        let mut seen = HashSet::new();
        let a = salvo_key(7, u32::MAX, 1000);
        assert!(seen.insert(a.0)); // first frame
        assert!(!seen.insert(salvo_key(7, u32::MAX, 1000).0)); // later frame, same salvo
        let b = salvo_key(7, u32::MAX, 2500);
        assert!(seen.insert(b.0)); // different fired time
        assert_ne!(a.1, b.1);
        assert_ne!(a.1, salvo_key(8, u32::MAX, 1000).1);
        let real = salvo_key(7, 42, 1000);
        assert_eq!(real.1, "7:42");
        assert_eq!(real.0, salvo_key(7, 42, 9999).0); // fired time ignored
    }
}

fn reconcile_shell_impact(shell: &mut ShellEvent, fired_at: i64, impact_at: i64, target: Point) {
    if shell.impact_recorded
        || impact_at <= fired_at
        || !target.x.is_finite()
        || !target.y.is_finite()
    {
        return;
    }
    let old_duration = shell.flight_ms.max(1) as f64;
    let duration = impact_at - fired_at;
    let dx = shell.target.x - shell.origin.x;
    let dy = shell.target.y - shell.origin.y;
    let length_squared = dx * dx + dy * dy;
    for point in &mut shell.path {
        let progress = if length_squared > 0.0 {
            ((point.x - shell.origin.x) * dx + (point.y - shell.origin.y) * dy) / length_squared
        } else {
            0.0
        }
        .clamp(0.0, 1.0);
        point.t = fired_at
            + (((point.t - fired_at) as f64 / old_duration) * duration as f64).round() as i64;
        point.x = shell.origin.x + (target.x - shell.origin.x) * progress;
        point.y = shell.origin.y + (target.y - shell.origin.y) * progress;
    }
    if let Some(last) = shell.path.last_mut() {
        last.t = impact_at;
        last.x = target.x;
        last.y = target.y;
    }
    shell.flight_ms = duration;
    shell.target = target;
    shell.impact_recorded = true;
}

#[cfg(test)]
mod shell_tests {
    use super::*;

    #[test]
    fn invalid_collision_does_not_turn_an_unconfirmed_shell_into_a_hit() {
        let mut shell = ShellEvent {
            id: "miss".into(),
            origin: Point { x: 0.1, y: 0.2 },
            target: Point { x: 0.7, y: 0.8 },
            flight_ms: 5000,
            speed: 800.0,
            impact_recorded: false,
            impact_target_guess_id: None,
            path: vec![
                ShellSample { t: 1000, x: 0.1, y: 0.2 },
                ShellSample { t: 6000, x: 0.7, y: 0.8 },
            ],
        };
        let unchanged = serde_json::to_value(&shell).unwrap();
        for (time, target) in [
            (1000, Point { x: 0.9, y: 0.9 }),
            (999, Point { x: 0.9, y: 0.9 }),
            (6000, Point { x: f32::NAN, y: 0.9 }),
            (6000, Point { x: 0.9, y: f32::INFINITY }),
        ] {
            reconcile_shell_impact(&mut shell, 1000, time, target);
            assert_eq!(serde_json::to_value(&shell).unwrap(), unchanged);
        }
        // Without a usable collision, retain the launch trajectory. Never snap
        // it to a nearby moving ship just because one could be the target.
        assert!(!shell.impact_recorded);
        assert!(shell.impact_target_guess_id.is_none());
    }

    #[test]
    fn lethal_impact_ends_tracer_and_preserves_ballistic_progress() {
        let mut shell = ShellEvent {
            id: "1".into(),
            origin: Point { x: 0.0, y: 0.0 },
            target: Point { x: 1.0, y: 0.0 },
            flight_ms: 27000,
            speed: 800.0,
            impact_recorded: false,
            impact_target_guess_id: None,
            path: vec![
                ShellSample {
                    t: 1000,
                    x: 0.0,
                    y: 0.0,
                },
                ShellSample {
                    t: 14500,
                    x: 0.6,
                    y: 0.0,
                },
                ShellSample {
                    t: 28000,
                    x: 1.0,
                    y: 0.0,
                },
            ],
        };
        reconcile_shell_impact(&mut shell, 1000, 9000, Point { x: 0.8, y: 0.2 });
        assert_eq!(shell.flight_ms, 8000);
        assert_eq!(shell.path[1].t, 5000);
        assert!((shell.path[1].x - 0.48).abs() < 0.0001);
        assert_eq!(shell.path.last().unwrap().t, 9000);
        assert_eq!(shell.path.last().unwrap().x, 0.8);
        // A later exit/ricochet record must not resurrect the projectile.
        reconcile_shell_impact(&mut shell, 1000, 10000, Point { x: 1.0, y: 1.0 });
        assert_eq!(shell.flight_ms, 8000);
    }
}

fn build_teams(entities: &[EntityDescriptor]) -> Vec<TeamDescriptor> {
    let mut relations: BTreeMap<String, String> = BTreeMap::new();
    for entity in entities {
        relations
            .entry(entity.team_id.clone())
            .or_insert_with(|| entity.relation.clone());
    }
    relations
        .into_iter()
        .map(|(id, relation)| {
            // Team colors follow the TFD Engine design system: interactive teal
            // for allies, destructive red for enemies.
            let (name, color) = if relation == "enemy" {
                ("Enemy", "#f2665c")
            } else {
                ("Allied", "#2fd6a6")
            };
            TeamDescriptor {
                id,
                name: name.to_string(),
                color: color.to_string(),
            }
        })
        .collect()
}

fn normalize_vec<T>(items: &mut Vec<T>, start: i64, mut time: impl FnMut(&mut T) -> &mut i64) {
    items.retain_mut(|item| {
        let value = time(item);
        if *value < start {
            return false;
        }
        *value -= start;
        true
    });
}

/// Normalize state tracks without discarding the state already established
/// during the battle countdown. The last pre-start value becomes the t=0
/// baseline; later values retain their relative battle time.
fn normalize_step_vec<T>(items: &mut Vec<T>, start: i64, mut time: impl FnMut(&mut T) -> &mut i64) {
    let mut baseline = None;
    let mut normalized = Vec::with_capacity(items.len());
    for mut item in items.drain(..) {
        let original = *time(&mut item);
        if original < start {
            baseline = Some(item);
        } else {
            *time(&mut item) = original - start;
            normalized.push(item);
        }
    }
    if let Some(mut item) = baseline {
        *time(&mut item) = 0;
        normalized.insert(0, item);
    }
    *items = normalized;
}

/// Grouped-baseline normalization for multi-entity sample streams: per id,
/// the last pre-start sample becomes the t=0 baseline (matching the cap/buff
/// treatment) and later samples keep their relative battle time.
fn normalize_grouped<T: Clone>(
    items: &mut Vec<T>,
    start: i64,
    id: impl Fn(&T) -> String,
    mut time: impl FnMut(&mut T) -> &mut i64,
) {
    let mut baselines = BTreeMap::<String, T>::new();
    let mut normalized = Vec::with_capacity(items.len());
    for mut item in items.drain(..) {
        if *time(&mut item) < start {
            baselines.insert(id(&item), item);
        } else {
            *time(&mut item) -= start;
            normalized.push(item);
        }
    }
    for mut item in baselines.into_values() {
        *time(&mut item) = 0;
        normalized.push(item);
    }
    normalized.sort_by_key(|item| {
        let mut probe = item.clone();
        (*time(&mut probe), id(item))
    });
    *items = normalized;
}

fn normalize_caps(items: &mut Vec<CapSample>, start: i64) {
    let mut baselines = BTreeMap::<String, CapSample>::new();
    let mut normalized = Vec::with_capacity(items.len());
    for mut sample in items.drain(..) {
        if sample.t < start {
            baselines.insert(sample.id.clone(), sample);
        } else {
            sample.t -= start;
            normalized.push(sample);
        }
    }
    for mut sample in baselines.into_values() {
        sample.t = 0;
        normalized.push(sample);
    }
    normalized.sort_by(|left, right| left.t.cmp(&right.t).then_with(|| left.id.cmp(&right.id)));
    *items = normalized;
}

fn normalize_buffs(items: &mut Vec<BuffSample>, start: i64) {
    let mut baselines = BTreeMap::<String, BuffSample>::new();
    let mut normalized = Vec::with_capacity(items.len());
    for mut sample in items.drain(..) {
        sample.activation_at = sample
            .activation_at
            .map(|activation| (activation - start).max(0));
        if sample.t < start {
            baselines.insert(sample.id.clone(), sample);
        } else {
            sample.t -= start;
            normalized.push(sample);
        }
    }
    for mut sample in baselines.into_values() {
        sample.t = 0;
        normalized.push(sample);
    }
    normalized.sort_by(|left, right| left.t.cmp(&right.t).then_with(|| left.id.cmp(&right.id)));
    *items = normalized;
}

/// Friendly penetration-quality label for a resolved shell hit, or None when
/// the hit type is not a shell interaction we surface.
fn shell_hit_quality(shell_hit: Option<&ShellHitType>) -> Option<&'static str> {
    Some(match shell_hit? {
        ShellHitType::Normal => "penetration",
        ShellHitType::MajorHit => "citadel",
        ShellHitType::Overpenetration | ShellHitType::ExitOverpenetration => "overpen",
        ShellHitType::NoPenetration => "shatter",
        ShellHitType::Ricochet => "ricochet",
        ShellHitType::Underwater => "underwater",
        ShellHitType::None => return None,
    })
}

fn chat_channel_name(channel: &wows_replays::analyzer::battle_controller::ChatChannel) -> String {
    use wows_replays::analyzer::battle_controller::ChatChannel;
    match channel {
        ChatChannel::Division => "division".to_string(),
        ChatChannel::Global => "global".to_string(),
        ChatChannel::Team => "team".to_string(),
        ChatChannel::System => "system".to_string(),
        ChatChannel::Unknown(raw) => raw.to_ascii_lowercase(),
    }
}

fn ms(clock: GameClock) -> i64 {
    (clock.seconds() * 1_000.0).round() as i64
}

fn same_clock(left: GameClock, right: GameClock) -> bool {
    (left.seconds() - right.seconds()).abs() < 0.000_1
}

fn distance(ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    (bx - ax).hypot(by - ay)
}

fn normalize_degrees(value: f32) -> f32 {
    value.rem_euclid(360.0)
}

fn angular_distance(left: f32, right: f32) -> f32 {
    ((right - left + 180.0).rem_euclid(360.0) - 180.0).abs()
}

fn derive_course(
    previous: Option<&ShipSample>,
    now: i64,
    point: Point,
    heading_deg: f32,
    visible: bool,
) -> f32 {
    let Some(previous) = previous else {
        return heading_deg;
    };
    let elapsed = (now - previous.t) as f32 / 1_000.0;
    if !visible || !previous.visible || !(0.02..=2.0).contains(&elapsed) {
        return previous.course_deg;
    }
    let dx = point.x - previous.x;
    let dy = point.y - previous.y;
    let normalized_distance = dx.hypot(dy);
    if normalized_distance < 0.000_001 {
        return previous.course_deg;
    }

    // Screen Y grows southward, hence atan2(dx, -dy) yields compass degrees
    // (0 north, 90 east). Physical speed needs a separately validated mapping
    // from BigWorld units, so this exporter intentionally does not invent it.
    normalize_degrees(dx.atan2(-dy).to_degrees())
}

fn cap_label(index: usize) -> String {
    const LABELS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    LABELS
        .get(index)
        .map(|label| (*label as char).to_string())
        .unwrap_or_else(|| format!("CAP-{index}"))
}

fn fallback_ship_name(raw: &str) -> String {
    raw.split_once('_')
        .map(|(_, name)| name.replace('_', " "))
        .unwrap_or_else(|| raw.to_string())
}

fn normalize_species(raw: String) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "aircarrier" | "aircraftcarrier" => "carrier".to_string(),
        other => other.to_string(),
    }
}

#[allow(dead_code)]
fn _is_replay(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("wowsreplay"))
}


#[cfg(test)]
mod owner_stats_tests {
    use super::*;

    #[test]
    fn sparse_absolute_counts_preserve_earning_time_and_corrections() {
        let mut track = Vec::new();
        push_owner_stats(&mut track, OwnerStatsSample::default());
        push_owner_stats(&mut track, OwnerStatsSample { t: 100, ..Default::default() });
        let earned = OwnerStatsSample { t: 1500, damage: 1200.0, ribbons: BTreeMap::from([("RIBBON_BURN".into(), 2)]), ..Default::default() };
        push_owner_stats(&mut track, earned.clone());
        push_owner_stats(&mut track, OwnerStatsSample { t: 1600, ..earned.clone() });
        push_owner_stats(&mut track, OwnerStatsSample { t: 1700, ribbons: BTreeMap::from([("RIBBON_BURN".into(), 1)]), ..earned });
        assert_eq!(track.len(), 3);
        normalize_step_vec(&mut track, 500, |sample| &mut sample.t);
        assert_eq!(track.iter().map(|s| s.t).collect::<Vec<_>>(), vec![0, 1000, 1200]);
        assert!(track[0].ribbons.is_empty());
        assert_eq!(track[1].ribbons["RIBBON_BURN"], 2);
        assert_eq!(track[2].ribbons["RIBBON_BURN"], 1);
    }
}

#[cfg(test)]
mod ending_tests {
    use super::replay_outcome;
    #[test]
    fn result_is_relative_to_replay_owner_and_unknown_is_not_a_loss() {
        assert_eq!(replay_outcome(Some(0), Some("0")), Some("victory"));
        assert_eq!(replay_outcome(Some(1), Some("0")), Some("defeat"));
        assert_eq!(replay_outcome(Some(1), Some("1")), Some("victory"));
        assert_eq!(replay_outcome(Some(-1), Some("0")), Some("draw"));
        assert_eq!(replay_outcome(None, Some("0")), None);
        assert_eq!(replay_outcome(Some(0), None), None);
    }
}

#[cfg(test)]
mod catalog_name_tests {
    use super::*;

    #[test]
    fn map_key_is_uppercased_without_spaces_prefix() {
        assert_eq!(map_catalog_key("spaces/22_tierra_del_fuego").as_deref(), Some("IDS_SPACES/22_TIERRA_DEL_FUEGO"));
        assert_eq!(map_catalog_key("19_OC_prey").as_deref(), Some("IDS_SPACES/19_OC_PREY"));
        assert_eq!(map_catalog_key("spaces/"), None);
    }

    #[test]
    fn ship_key_uses_index_before_first_separator() {
        assert_eq!(ship_catalog_key("PGSB708-Bismarck-1941").as_deref(), Some("IDS_PGSB708"));
        assert_eq!(ship_catalog_key("pisd710_x").as_deref(), Some("IDS_PISD710"));
        assert_eq!(ship_catalog_key(""), None);
        assert_eq!(ship_catalog_key("bad key"), None);
    }

    #[test]
    fn achievement_names_resolve_through_candidate_keys() {
        let catalog: HashMap<&str, &str> = HashMap::from([
            ("IDS_ACHIEVEMENT_ATBA_CALIBER", "Close Quarters Expert"),
            ("IDS_ACHIEVEMENT_INSTANT_KILL", "Devastating Strike"),
            ("IDS_ACHIEVEMENT_CLASSDESTROY_SQUAD", "General Offensive"),
            ("IDS_ACHIEVEMENT_MAIN_CALIBER_SQUAD", "Strike Team"),
            ("IDS_ACHIEVEMENT_SUPPORT_SQUAD", "Shoulder to Shoulder"),
            ("IDS_ACHIEVEMENT_FRAG_SQUAD", "Brothers-in-Arms"),
            ("IDS_ACHIEVEMENT_WARRIOR_SQUAD", "Coordinated Attack"),
            ("IDS_ACHIEVEMENT_RETRIBUTION", "It's Just a Flesh Wound!"),
            ("IDS_ACHIEVEMENT_HEADBUTT", "Die-Hard"),
            ("IDS_ACHIEVEMENT_AIR_DEFENSE_EXPERT", "AA Defense Expert"),
            ("IDS_ACHIEVEMENT_WARRIOR", "Kraken Unleashed!"),
            ("IDS_ACHIEVEMENT_PVE_HERO_DAM_ENEM", "Assistant"),
        ]);
        let lookup = |key: &str| catalog.get(key).map(|s| s.to_string());
        for (code, want) in [
            ("PCH020_ATBACaliber", "Close Quarters Expert"),
            ("PCH011_InstantKill", "Devastating Strike"),
            ("PCH365_ClassDestroy_Squad", "General Offensive"),
            ("PCH364_MainCaliber_Squad", "Strike Team"),
            ("PCH367_Support_Squad", "Shoulder to Shoulder"),
            ("PCH368_Frag_Squad", "Brothers-in-Arms"),
            ("PCH366_Warrior_Squad", "Coordinated Attack"),
            ("PCH010_Retribution", "It's Just a Flesh Wound!"),
            ("PCH014_Headbutt", "Die-Hard"),
            ("PCH174_AirDefenseExpert", "AA Defense Expert"),
            ("PCH023_Warrior", "Kraken Unleashed!"),
            ("PCH118_PVE_HERO_DAM_ENEM", "Assistant"),
        ] {
            assert_eq!(resolve_achievement_name(code, lookup).as_deref(), Some(want), "{code}");
        }
        assert_eq!(resolve_achievement_name("PCH159_CLAN_LEAGUE_2", lookup), None);
        assert_eq!(resolve_achievement_name("4281525168", lookup), None);
        assert_eq!(resolve_achievement_name("", lookup), None);
    }

    #[test]
    fn achievement_candidates_are_capped() {
        let keys = achievement_catalog_keys("PCH001_AaBbCcDdEeFfGgHhIiJjKkLl_MmNn");
        assert_eq!(keys.len(), ACHIEVEMENT_CANDIDATE_CAP);
        assert_eq!(achievement_catalog_keys("PCH011_InstantKill"), ["IDS_ACHIEVEMENT_INSTANTKILL", "IDS_ACHIEVEMENT_INSTANT_KILL"]);
    }

    fn bot_catalog() -> HashMap<&'static str, &'static str> {
        HashMap::from([
            ("IDS_OP_14_ENEMY_WAVE_14", "Gimu 4"),
            ("IDS_OP_14_KEY_OBJECT_ALLY", "Eagle"),
            ("IDS_OP_14_ENEMY_WAVE_ADD_4", "Mato 4"),
            ("IDS_OP_14_ENEMY_WAVE_310", "Nensho 10"),
        ])
    }

    #[test]
    fn resolve_player_name_maps_bot_keys_only() {
        let catalog = bot_catalog();
        let lookup = |key: &str| catalog.get(key).map(|s| s.to_string());
        for (raw, want) in [
            ("IDS_OP_14_ENEMY_WAVE_14", "Gimu 4"),
            ("IDS_OP_14_KEY_OBJECT_ALLY", "Eagle"),
            ("IDS_OP_14_ENEMY_WAVE_ADD_4", "Mato 4"),
            ("IDS_OP_14_ENEMY_WAVE_310", "Nensho 10"),
        ] {
            assert_eq!(resolve_player_name(raw, lookup), want);
        }
        // Human names, key-like names missing from the catalog, lowercase and
        // partial matches stay raw.
        for raw in [
            "Helmi", "IDS_UNKNOWN_KEY", "ids_op_14_enemy_wave_14", "IDS_",
            "prefix IDS_OP_14_ENEMY_WAVE_14", "IDS_OP_14_ENEMY_WAVE_14 ", "IDS_op_14", "",
        ] {
            assert_eq!(resolve_player_name(raw, lookup), raw);
        }
        // No catalog at all: raw stays.
        assert_eq!(resolve_player_name("IDS_OP_14_ENEMY_WAVE_14", |_| None), "IDS_OP_14_ENEMY_WAVE_14");
    }

    fn test_entity(id: &str, player_name: &str) -> EntityDescriptor {
        EntityDescriptor {
            id: id.into(),
            team_id: "1".into(),
            relation: "enemy".into(),
            player_name: player_name.into(),
            clan: None,
            division_id: None,
            division_label: None,
            ship_name: String::new(),
            ship_code: String::new(),
            tier: None,
            species: "unknown".into(),
            max_hp: 0.0,
        }
    }

    #[test]
    fn scene_names_resolve_bots_and_keep_humans() {
        let catalog = bot_catalog();
        let lookup = |key: &str| catalog.get(key).map(|s| s.to_string());
        let mut entities = vec![
            test_entity("1", "Helmi"),
            test_entity("2", "IDS_OP_14_ENEMY_WAVE_14"),
            test_entity("3", "IDS_OP_14_MISSING"),
        ];
        let mut chat = vec![
            ChatEvent { t: 0, sender_id: "2".into(), sender_name: "IDS_OP_14_ENEMY_WAVE_14".into(), channel: "all".into(), message: "hi".into() },
            ChatEvent { t: 1, sender_id: "1".into(), sender_name: "Helmi".into(), channel: "all".into(), message: "yo".into() },
        ];
        resolve_scene_player_names(&mut entities, &mut chat, lookup);
        let names: Vec<_> = entities.iter().map(|e| e.player_name.as_str()).collect();
        assert_eq!(names, ["Helmi", "Gimu 4", "IDS_OP_14_MISSING"]);
        // The sender id was matched on the raw name earlier and stays; only the
        // displayed sender name changes.
        assert_eq!((chat[0].sender_id.as_str(), chat[0].sender_name.as_str()), ("2", "Gimu 4"));
        assert_eq!((chat[1].sender_id.as_str(), chat[1].sender_name.as_str()), ("1", "Helmi"));
    }

    #[test]
    fn missing_catalog_gives_none() {
        let dir = std::env::temp_dir().join("tfd-no-such-game-dir");
        assert_eq!(map_display_name(&dir, "spaces/22_tierra_del_fuego"), None);
        assert_eq!(ship_display_name(&dir, "PGSB708"), None);
        assert_eq!(achievement_display_name(&dir, "PCH011_InstantKill"), None);
        assert!(achievement_display_names(&dir, ["PCH011_InstantKill"]).is_empty());
    }

    #[test]
    #[ignore = "needs the installed client at C:\\Games\\World_of_Warships"]
    fn real_client_official_names() {
        let dir = Path::new("C:\\Games\\World_of_Warships");
        assert_eq!(map_display_name(dir, "spaces/22_tierra_del_fuego").as_deref(), Some("Land of Fire"));
        assert_eq!(map_display_name(dir, "spaces/45_Zigzag").as_deref(), Some("Loop"));
        assert_eq!(map_display_name(dir, "spaces/19_OC_prey").as_deref(), Some("Trap"));
        assert_eq!(ship_display_name(dir, "PGSB708").as_deref(), Some("Bismarck\u{a0}'41"));
        assert_eq!(ship_display_name(dir, "PISD710").as_deref(), Some("A. da Barbiano"));
    }
}
