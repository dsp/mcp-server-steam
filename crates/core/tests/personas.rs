//! Realistic libraries run through the real `SteamAdvisor` on the fakes.
//!
//! Small synthetic libraries cannot tell a good ranking from a bad one:
//! everything fits. These personas own what real players own (a few
//! favourites with hundreds of hours, a long tail of bundle games) and
//! see a store front of real, well-known games next to plausible filler.
//! The assertions are about order, which is what a user notices: the
//! sequel above the shovelware, the obvious backlog pick near the top.
//!
//! Tags are the top community tags of the real store pages, as best
//! remembered. To read what each persona would be told, set
//! `PERSONA_REPORT_DIR` to a directory; every persona writes one text
//! file there:
//!
//! `PERSONA_REPORT_DIR=/tmp/personas cargo test -p steam-mcp-core --test personas`
#![allow(clippy::unwrap_used)]

mod common;

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use common::{DAY, QUIET, World, player};
use steam_mcp_core::advisor::{Advisor, AnalysisDepth, NoProgress};
use steam_mcp_core::model::{FeaturedLists, OwnedGame, ReviewSummary, StoreApp, WishlistItem};
use steam_mcp_core::output::{
    Confidence, DealRequest, RecommendRequest, RecommendationSet, RecommendationSource,
    TasteProfile, Verdict,
};
use steam_mcp_core::testing::{FakeSteam, owned, price, store_app};
use steam_mcp_core::{AdvisorConfig, AppId, SteamId};

struct G(
    u32,          // app id
    &'static str, // name
    &'static str, // tags, most relevant first, '|' separated
    &'static str, // genres
    &'static str, // developer
    u32,          // percent positive
    u32,          // review count
    u64,          // regular price in cents (0 = free)
    u8,           // discount percent
);

const SP: &[&str] = &[
    "Single-player",
    "Steam Achievements",
    "Full controller support",
    "Steam Cloud",
    "Family Sharing",
];
const MP: &[&str] = &[
    "Multi-player",
    "Online PvP",
    "Steam Achievements",
    "Steam Trading Cards",
    "In-App Purchases",
];
const COOP: &[&str] = &[
    "Single-player",
    "Multi-player",
    "Co-op",
    "Online Co-op",
    "Steam Achievements",
    "Full controller support",
    "Steam Cloud",
];

#[rustfmt::skip]
const CATALOG: &[G] = &[
    G(1245620, "ELDEN RING", "Souls-like|Open World|Dark Fantasy|RPG|Difficult|Action RPG|Third Person|Fantasy|Singleplayer|Co-op", "Action|RPG", "FromSoftware", 93, 700_000, 5999, 0),
    G(374320, "DARK SOULS III", "Souls-like|Dark Fantasy|Difficult|RPG|Atmospheric|Action RPG|Third Person|Co-op|Singleplayer", "Action", "FromSoftware", 94, 300_000, 5999, 50),
    G(570940, "DARK SOULS: REMASTERED", "Souls-like|Dark Fantasy|RPG|Difficult|Action RPG|Atmospheric|Third Person|Singleplayer", "Action", "FromSoftware", 90, 80_000, 3999, 0),
    G(814380, "Sekiro: Shadows Die Twice", "Souls-like|Difficult|Action|Ninja|Singleplayer|Stealth|Third Person|Dark Fantasy", "Action|Adventure", "FromSoftware", 95, 250_000, 5999, 50),
    G(1627720, "Lies of P", "Souls-like|Dark Fantasy|Action RPG|Difficult|Singleplayer|Steampunk|Third Person|Atmospheric", "Action|RPG", "NEOWIZ", 92, 60_000, 5999, 40),
    G(1888160, "ARMORED CORE VI", "Mechs|Action|Robots|Character Customization|Third-Person Shooter|Difficult|Sci-fi|PvP", "Action", "FromSoftware", 88, 60_000, 5999, 0),
    G(367520, "Hollow Knight", "Metroidvania|Souls-like|Platformer|Great Soundtrack|2D|Difficult|Atmospheric|Indie|Singleplayer", "Action|Adventure|Indie", "Team Cherry", 97, 400_000, 1499, 0),
    G(1030300, "Hollow Knight: Silksong", "Metroidvania|Souls-like|Difficult|2D|Platformer|Indie|Great Soundtrack|Singleplayer", "Action|Adventure|Indie", "Team Cherry", 90, 120_000, 1999, 0),
    G(588650, "Dead Cells", "Roguelite|Metroidvania|Action Roguelike|Souls-like|Pixel Graphics|2D|Difficult|Indie", "Action|Indie", "Motion Twin", 97, 140_000, 2499, 50),
    G(292030, "The Witcher 3: Wild Hunt", "Open World|RPG|Story Rich|Atmospheric|Mature|Fantasy|Choices Matter|Third Person|Singleplayer", "RPG", "CD PROJEKT RED", 96, 750_000, 3999, 80),
    G(1091500, "Cyberpunk 2077", "Cyberpunk|Open World|Nudity|RPG|Singleplayer|Sci-fi|Futuristic|FPS|Story Rich", "RPG", "CD PROJEKT RED", 85, 700_000, 5999, 65),
    G(1086940, "Baldur's Gate 3", "RPG|Choices Matter|Story Rich|Character Customization|Turn-Based Combat|Dungeons & Dragons|CRPG|Fantasy|Co-op", "Adventure|RPG|Strategy", "Larian Studios", 96, 650_000, 5999, 0),
    G(435150, "Divinity: Original Sin 2", "Tactical RPG|Exploration|Story Rich|Turn-Based Combat|CRPG|Fantasy|Co-op|RPG", "Adventure|RPG|Strategy", "Larian Studios", 95, 160_000, 4499, 70),
    G(632470, "Disco Elysium", "Story Rich|Choices Matter|Detective|RPG|Singleplayer|CRPG|Atmospheric|Great Soundtrack", "RPG", "ZA/UM", 93, 100_000, 3999, 75),
    G(1903340, "Clair Obscur: Expedition 33", "JRPG|Turn-Based Combat|Story Rich|RPG|Fantasy|Singleplayer|Great Soundtrack|Dark Fantasy", "RPG", "Sandfall Interactive", 94, 130_000, 4999, 20),
    G(489830, "The Elder Scrolls V: Skyrim Special Edition", "Open World|RPG|Adventure|Singleplayer|Fantasy|Moddable|Dragons|First-Person", "RPG", "Bethesda Game Studios", 94, 200_000, 3999, 75),
    G(377160, "Fallout 4", "Open World|Post-apocalyptic|Exploration|Singleplayer|RPG|Atmospheric|Shooter|Adventure", "RPG", "Bethesda Game Studios", 83, 260_000, 1999, 75),
    G(1145360, "Hades", "Action Roguelike|Roguelike|Hack and Slash|Indie|Great Soundtrack|Mythology|Action|Story Rich", "Action|Indie|RPG", "Supergiant Games", 98, 260_000, 2499, 0),
    G(1145350, "Hades II", "Action Roguelike|Roguelike|Hack and Slash|Mythology|Action|Indie|Female Protagonist|Great Soundtrack", "Action|Indie|RPG", "Supergiant Games", 95, 110_000, 2999, 0),
    G(646570, "Slay the Spire", "Roguelike Deckbuilder|Card Battler|Roguelike|Deckbuilding|Turn-Based|Strategy|Card Game|Singleplayer", "Indie|Strategy", "Mega Crit", 97, 170_000, 2499, 0),
    G(2379780, "Balatro", "Roguelike Deckbuilder|Card Game|Roguelike|Deckbuilding|Poker|Singleplayer|Addictive|Strategy", "Casual|Indie|Strategy", "LocalThunk", 98, 150_000, 1499, 0),
    G(1794680, "Vampire Survivors", "Action Roguelike|Bullet Hell|Pixel Graphics|Roguelite|Casual|Arcade|Indie|2D", "Action|Casual|Indie|RPG", "poncle", 98, 230_000, 499, 0),
    G(632360, "Risk of Rain 2", "Action Roguelike|Third-Person Shooter|Multiplayer|Roguelike|Co-op|Looter Shooter|Roguelite|Action", "Action|Indie", "Hopoo Games", 92, 190_000, 2499, 67),
    G(413150, "Stardew Valley", "Farming Sim|Life Sim|Pixel Graphics|RPG|Multiplayer|Relaxing|Agriculture|Indie|Simulation", "Indie|RPG|Simulation", "ConcernedApe", 98, 800_000, 1499, 0),
    G(289070, "Sid Meier's Civilization VI", "Strategy|Turn-Based Strategy|4X|Multiplayer|Historical|Grand Strategy|Singleplayer|City Builder", "Strategy", "Firaxis Games", 86, 250_000, 5999, 90),
    G(394360, "Hearts of Iron IV", "Grand Strategy|World War II|Strategy|War|Military|Historical|Multiplayer|Simulation", "Simulation|Strategy", "Paradox Development Studio", 90, 250_000, 4999, 70),
    G(281990, "Stellaris", "Space|Grand Strategy|4X|Sci-fi|Strategy|Real-Time with Pause|Multiplayer|Singleplayer", "Simulation|Strategy", "Paradox Development Studio", 87, 130_000, 3999, 75),
    G(1158310, "Crusader Kings III", "Grand Strategy|Medieval|Strategy|RPG|Historical|Simulation|Character Customization|Singleplayer", "RPG|Simulation|Strategy", "Paradox Development Studio", 91, 90_000, 4999, 60),
    G(255710, "Cities: Skylines", "City Builder|Simulation|Building|Management|Strategy|Sandbox|Moddable|Singleplayer", "Simulation|Strategy", "Colossal Order Ltd.", 93, 200_000, 2999, 70),
    G(949230, "Cities: Skylines II", "City Builder|Simulation|Building|Management|Strategy|Sandbox|Economy|Singleplayer", "Simulation|Strategy", "Colossal Order Ltd.", 54, 70_000, 4999, 50),
    G(427520, "Factorio", "Automation|Base Building|Resource Management|Sandbox|Crafting|Building|Strategy|Management", "Casual|Indie|Simulation|Strategy", "Wube Software LTD.", 97, 200_000, 3500, 0),
    G(526870, "Satisfactory", "Automation|Base Building|Open World|Crafting|Building|Factory|Sandbox|First-Person|Co-op", "Adventure|Indie|Simulation|Strategy", "Coffee Stain Studios", 97, 220_000, 3999, 30),
    G(294100, "RimWorld", "Colony Sim|Base Building|Survival|Strategy|Sandbox|Simulation|Management|Moddable", "Indie|Simulation|Strategy", "Ludeon Studios", 98, 190_000, 3499, 0),
    G(620, "Portal 2", "Puzzle|Co-op|First-Person|Sci-fi|Comedy|Singleplayer|Funny|Puzzle Platformer", "Action|Adventure", "Valve", 98, 400_000, 999, 90),
    G(753640, "Outer Wilds", "Exploration|Space|Mystery|Puzzle|Atmospheric|Adventure|Open World|Story Rich|Singleplayer", "Action|Adventure", "Mobius Digital", 95, 90_000, 2499, 40),
    G(504230, "Celeste", "Precision Platformer|Difficult|Pixel Graphics|2D|Platformer|Great Soundtrack|Story Rich|Indie", "Action|Adventure|Indie", "Maddy Makes Games", 97, 110_000, 1999, 75),
    G(730, "Counter-Strike 2", "FPS|Shooter|Multiplayer|Competitive|Action|Team-Based|eSports|Tactical|PvP", "Action|Free To Play", "Valve", 86, 9_000_000, 0, 0),
    G(570, "Dota 2", "Free to Play|MOBA|Multiplayer|Strategy|eSports|Team-Based|Competitive|PvP", "Action|Strategy|Free To Play", "Valve", 81, 2_500_000, 0, 0),
    G(1172470, "Apex Legends", "Free to Play|Battle Royale|Multiplayer|FPS|Shooter|Hero Shooter|First-Person|PvP", "Action|Adventure|Free To Play", "Respawn", 67, 1_000_000, 0, 0),
    G(2767030, "Marvel Rivals", "Free to Play|Hero Shooter|Multiplayer|Superhero|Third-Person Shooter|PvP|Team-Based|Action", "Action|Free To Play", "NetEase Games", 77, 350_000, 0, 0),
    G(578080, "PUBG: BATTLEGROUNDS", "Survival|Shooter|Battle Royale|Multiplayer|FPS|PvP|Third-Person Shooter|Action", "Action|Adventure|Massively Multiplayer|Free To Play", "KRAFTON, Inc.", 59, 2_500_000, 0, 0),
    G(553850, "HELLDIVERS 2", "Online Co-Op|Third-Person Shooter|Multiplayer|PvE|Co-op|Shooter|Sci-fi|Action", "Action", "Arrowhead Game Studios", 78, 750_000, 3999, 20),
    G(2933620, "Call of Duty: Black Ops 6", "FPS|Multiplayer|Shooter|Action|Zombies|PvP|Military|War", "Action", "Treyarch", 58, 40_000, 6999, 35),
    G(271590, "Grand Theft Auto V", "Open World|Action|Multiplayer|Crime|Automobile Sim|Third Person|First-Person|Shooter", "Action|Adventure", "Rockstar North", 87, 1_700_000, 2999, 50),
    G(1174180, "Red Dead Redemption 2", "Open World|Story Rich|Western|Adventure|Multiplayer|Action|Realistic|Atmospheric|Singleplayer", "Action|Adventure", "Rockstar Games", 92, 650_000, 5999, 75),
    G(2050650, "Resident Evil 4", "Survival Horror|Horror|Action|Third-Person Shooter|Zombies|Remake|Singleplayer|Story Rich", "Action|Adventure", "CAPCOM Co., Ltd.", 97, 110_000, 3999, 50),
    G(381210, "Dead by Daylight", "Horror|Survival Horror|Multiplayer|Online Co-Op|Survival|Co-op|Stealth|Gore", "Action", "Behaviour Interactive Inc.", 79, 600_000, 1999, 60),
    G(739630, "Phasmophobia", "Horror|Online Co-Op|Multiplayer|Psychological Horror|Co-op|VR|Supernatural|First-Person", "Action|Indie", "Kinetic Games", 96, 600_000, 1999, 0),
    G(1966720, "Lethal Company", "Online Co-Op|Horror|First-Person|Comedy|Co-op|Multiplayer|Survival Horror|Sci-fi", "Action|Adventure|Indie", "Zeekerss", 97, 400_000, 999, 0),
    G(892970, "Valheim", "Open World Survival Craft|Survival|Online Co-Op|Open World|Multiplayer|Building|Crafting|Exploration", "Action|Adventure|Indie|RPG", "Iron Gate AB", 94, 450_000, 1999, 50),
    G(105600, "Terraria", "Open World Survival Craft|Sandbox|Survival|2D|Multiplayer|Adventure|Pixel Graphics|Crafting", "Action|Adventure|Indie|RPG", "Re-Logic", 97, 1_100_000, 999, 50),
    G(548430, "Deep Rock Galactic", "Co-op|FPS|PvE|Multiplayer|Online Co-Op|Class-Based|Procedural Generation|Shooter", "Action", "Ghost Ship Games", 97, 300_000, 2999, 67),
    G(1426210, "It Takes Two", "Co-op|Multiplayer|Split Screen|Puzzle|Adventure|Local Co-Op|Story Rich|Online Co-Op", "Action|Adventure", "Hazelight", 95, 200_000, 3999, 75),
    G(2001120, "Split Fiction", "Co-op|Split Screen|Online Co-Op|Local Co-Op|Action-Adventure|Sci-fi|Fantasy|Multiplayer", "Action|Adventure", "Hazelight", 97, 60_000, 4999, 0),
    G(2358720, "Black Myth: Wukong", "Mythology|Action RPG|Action|Souls-like|RPG|Singleplayer|Story Rich|Third Person", "Action|Adventure|RPG", "Game Science", 96, 1_000_000, 5999, 20),
    G(1593500, "God of War", "Action|Singleplayer|Story Rich|Mythology|Adventure|Third Person|Hack and Slash|Combat", "Action|Adventure|RPG", "Santa Monica Studio", 97, 100_000, 4999, 60),
    G(582010, "Monster Hunter: World", "Co-op|Multiplayer|Action|Open World|RPG|Third Person|Hunting|Character Customization", "Action", "CAPCOM Co., Ltd.", 88, 300_000, 2999, 67),
    G(2246340, "Monster Hunter Wilds", "Action|Co-op|Multiplayer|Hunting|Open World|RPG|Third Person|Character Customization", "Action|Adventure|RPG", "CAPCOM Co., Ltd.", 52, 150_000, 6999, 30),
    G(990080, "Hogwarts Legacy", "Magic|Open World|Fantasy|Adventure|Singleplayer|RPG|Exploration|Third Person", "Action|Adventure|RPG", "Avalanche Software", 91, 250_000, 5999, 75),
    G(1551360, "Forza Horizon 5", "Racing|Open World|Driving|Multiplayer|Automobile Sim|Online Co-Op|Adventure|Realistic", "Action|Adventure|Racing|Simulation|Sports", "Playground Games", 88, 180_000, 5999, 50),
    G(2195250, "EA SPORTS FC 25", "Soccer|Sports|Football (Soccer)|Multiplayer|Simulation|Controller|PvP|Competitive", "Simulation|Sports", "EA Canada", 48, 60_000, 6999, 80),
    G(1332010, "Stray", "Cats|Adventure|Cyberpunk|Cute|Atmospheric|Singleplayer|Exploration|Third Person", "Adventure|Indie", "BlueTwelve Studio", 97, 130_000, 2999, 40),
    G(391540, "Undertale", "Great Soundtrack|Story Rich|Choices Matter|Multiple Endings|Pixel Graphics|Funny|RPG|Indie", "Indie|RPG", "tobyfox", 96, 220_000, 999, 0),
    G(268910, "Cuphead", "Difficult|Cartoon|Co-op|Platformer|Great Soundtrack|2D|Local Co-Op|Hand-drawn", "Action|Indie", "Studio MDHR", 96, 150_000, 1999, 30),
    G(1623730, "Palworld", "Open World Survival Craft|Multiplayer|Creature Collector|Survival|Open World|Crafting|Base Building|Co-op", "Action|Adventure|Indie|RPG", "Pocketpair", 94, 350_000, 2999, 25),
    G(975370, "Dwarf Fortress", "Colony Sim|Simulation|Base Building|Sandbox|City Builder|Procedural Generation|Strategy|Pixel Graphics", "Indie|Simulation|Strategy", "Bay 12 Games", 95, 30_000, 2999, 0),
    G(233860, "Kenshi", "Open World|Sandbox|RPG|Post-apocalyptic|Survival|Base Building|Singleplayer|Difficult", "Action|Indie|RPG|Simulation|Strategy", "Lo-Fi Games", 95, 80_000, 2999, 60),
    G(2420110, "Dread Hollow (indie horror)", "Psychological Horror|Horror|Walking Simulator|Atmospheric|First-Person|Indie|Short|Singleplayer", "Adventure|Indie", "Two Person Studio", 81, 420, 1299, 35),
    G(3100010, "Ashen Vigil (new souls-like)", "Souls-like|Action RPG|Dark Fantasy|Difficult|Third Person|Singleplayer|Indie|Atmospheric", "Action|RPG|Indie", "Small Embers", 88, 35, 2999, 10),
    G(3100020, "Generic Shovelware Quest", "Action|Adventure|Indie|Singleplayer|Casual|2D|Atmospheric|Great Soundtrack", "Action|Adventure|Indie|Casual", "Asset Flip LLC", 61, 140, 999, 90),
    G(3100030, "Crown of Ashes (untagged new release)", "", "", "Unknown Studio", 0, 0, 3999, 0),
];

fn app_of(g: &G) -> StoreApp {
    let tags: Vec<&str> = g.2.split('|').filter(|t| !t.is_empty()).collect();
    let mut app = store_app(g.0, g.1, &tags);
    app.genres =
        g.3.split('|')
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect();
    app.developers = vec![g.4.to_owned()];
    app.publishers = vec![g.4.to_owned()];
    let multiplayer = tags
        .iter()
        .any(|t| ["Multiplayer", "PvP", "MOBA", "Battle Royale"].contains(t));
    let coop = tags
        .iter()
        .any(|t| t.contains("Co-op") || t.contains("Co-Op"));
    let features = if coop {
        COOP
    } else if multiplayer {
        MP
    } else {
        SP
    };
    app.features = features.iter().map(|f| (*f).to_owned()).collect();
    let positive = (u64::from(g.6) * u64::from(g.5) / 100) as u32;
    app.reviews = (g.6 > 0).then(|| ReviewSummary {
        positive,
        negative: g.6 - positive,
        label: None,
    });
    if g.7 == 0 {
        app.is_free = true;
        app.price = None;
    } else {
        app.price = Some(price("USD", g.7, g.8));
    }
    if g.0 == 3100030 {
        app.reviews = None;
    }
    app
}

/// Deterministic pseudo-random numbers.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self, bound: u32) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) % u64::from(bound.max(1))) as u32
    }
}

const ARCHETYPES: &[(&str, &str, &str)] = &[
    (
        "Pixel Platformer",
        "Platformer|2D|Pixel Graphics|Indie|Singleplayer|Retro|Action|Difficult",
        "Action|Indie",
    ),
    (
        "Visual Novel",
        "Visual Novel|Anime|Story Rich|Cute|Romance|Singleplayer|Casual|2D",
        "Casual|Indie",
    ),
    (
        "Hidden Object",
        "Hidden Object|Casual|Puzzle|Point & Click|Adventure|Singleplayer|Relaxing|2D",
        "Adventure|Casual",
    ),
    (
        "RTS",
        "RTS|Strategy|Base Building|Multiplayer|War|Military|Singleplayer|Tactical",
        "Strategy",
    ),
    (
        "Arcade Racer",
        "Racing|Arcade|Driving|Multiplayer|Singleplayer|Sports|Controller|3D",
        "Racing|Sports",
    ),
    (
        "Indie Horror",
        "Horror|Psychological Horror|First-Person|Atmospheric|Indie|Singleplayer|Walking Simulator|Dark",
        "Adventure|Indie",
    ),
    (
        "Puzzle",
        "Puzzle|Logic|Minimalist|Casual|Singleplayer|Relaxing|Indie|2D",
        "Casual|Indie",
    ),
    (
        "Arena FPS",
        "FPS|Shooter|Action|Multiplayer|First-Person|Fast-Paced|Singleplayer|Gore",
        "Action",
    ),
    (
        "Roguelite",
        "Roguelite|Action Roguelike|Pixel Graphics|2D|Indie|Difficult|Dungeon Crawler|Singleplayer",
        "Action|Indie|RPG",
    ),
    (
        "Survival Craft",
        "Survival|Crafting|Open World Survival Craft|Sandbox|Multiplayer|Building|Open World|Early Access",
        "Adventure|Indie|Simulation",
    ),
    (
        "JRPG",
        "JRPG|Anime|RPG|Turn-Based Combat|Story Rich|Singleplayer|Party-Based RPG|Fantasy",
        "RPG",
    ),
    (
        "Point & Click",
        "Point & Click|Adventure|Story Rich|Comedy|Singleplayer|2D|Puzzle|Hand-drawn",
        "Adventure|Indie",
    ),
    (
        "City Builder",
        "City Builder|Simulation|Strategy|Management|Building|Singleplayer|Economy|Sandbox",
        "Simulation|Strategy",
    ),
    (
        "Action RPG",
        "Action RPG|Hack and Slash|RPG|Dungeon Crawler|Loot|Fantasy|Singleplayer|Co-op",
        "Action|RPG",
    ),
    (
        "Tower Defense",
        "Tower Defense|Strategy|Casual|Singleplayer|Indie|2D|Tactical|Cute",
        "Indie|Strategy",
    ),
    (
        "Walking Sim",
        "Walking Simulator|Exploration|Atmospheric|Story Rich|Short|Singleplayer|Indie|First-Person",
        "Adventure|Indie",
    ),
];

/// A bundle-filler game: plausible tags, middling reviews.
fn filler(id: u32, rng: &mut Lcg) -> StoreApp {
    let (kind, tags, genres) = ARCHETYPES[rng.next(ARCHETYPES.len() as u32) as usize];
    let tags: Vec<&str> = tags.split('|').collect();
    let mut app = store_app(id, &format!("{kind} #{id}"), &tags);
    app.genres = genres.split('|').map(str::to_owned).collect();
    app.features = SP.iter().map(|f| (*f).to_owned()).collect();
    let total = 20 + rng.next(4000);
    let pct = 55 + rng.next(42);
    let positive = total * pct / 100;
    app.reviews = Some(ReviewSummary {
        positive,
        negative: total - positive,
        label: None,
    });
    app.price = Some(price("USD", 499 + u64::from(rng.next(20)) * 100, 0));
    app
}

fn play(id: u32, hours: u32, days_ago: i64) -> OwnedGame {
    let name = CATALOG.iter().find(|g| g.0 == id).map_or("?", |g| g.1);
    OwnedGame {
        last_played: Some(QUIET - days_ago * DAY),
        ..owned(id, name, hours * 60)
    }
}

/// The store front and wishlist every persona sees.
fn storefront() -> (FeaturedLists, Vec<u32>) {
    let ids = |raw: &[u32]| raw.iter().copied().map(AppId).collect::<Vec<_>>();
    let featured = FeaturedLists {
        specials: ids(&[
            292030, 289070, 2195250, 3100020, 1174180, 620, 949230, 381210, 2933620, 1426210,
            504230, 233860, 2420110, 990080, 1551360,
        ]),
        top_sellers: ids(&[
            730, 1086940, 1245620, 2358720, 553850, 2246340, 1903340, 2767030, 271590, 1030300,
            2001120, 1145350,
        ]),
        new_releases: ids(&[3100010, 3100030, 1030300, 2001120, 1903340]),
        coming_soon: Vec::new(),
        most_played: ids(&[730, 570, 578080, 1172470, 2767030, 413150, 105600]),
    };
    (
        featured,
        vec![1627720, 1145350, 632470, 753640, 1888160, 2050650, 949230],
    )
}

struct Persona {
    name: &'static str,
    owned: Vec<OwnedGame>,
    extra_apps: Vec<StoreApp>,
    private: bool,
}

fn world_for(p: &Persona) -> World {
    let (featured, wishlist) = storefront();
    let mut apps: Vec<StoreApp> = CATALOG.iter().map(app_of).collect();
    apps.extend(p.extra_apps.iter().cloned());
    let steam = FakeSteam::new()
        .with_library(player(), p.owned.clone())
        .with_apps(apps)
        .with_featured(featured);
    let items: Vec<WishlistItem> = wishlist
        .iter()
        .enumerate()
        .map(|(i, id)| WishlistItem {
            app_id: AppId(*id),
            priority: i as u32 + 1,
            added_at: Some(QUIET - (30 + 40 * i as i64) * DAY),
        })
        .collect();
    steam.wishlists.lock().unwrap().insert(player(), items);
    if p.private {
        steam.make_private(player());
    }
    World::on(Arc::new(steam))
}

/// 1,200 games, 60 played: an RPG / souls-like / roguelike player who
/// buys every bundle.
fn hoarder() -> Persona {
    let mut rng = Lcg(7);
    let mut owned_games = vec![
        play(1245620, 310, 20),
        play(374320, 140, 400),
        play(570940, 60, 900),
        play(814380, 85, 200),
        play(367520, 70, 500),
        play(292030, 180, 1200),
        play(1086940, 220, 90),
        play(435150, 95, 700),
        play(1145360, 110, 150),
        play(646570, 240, 10),
        play(588650, 45, 600),
        play(2379780, 80, 5),
        play(489830, 260, 2000),
        play(377160, 90, 1500),
        play(1794680, 30, 300),
        play(391540, 9, 2500),
        play(1091500, 75, 350),
        play(504230, 22, 800),
        play(620, 14, 3000),
        play(413150, 35, 1000),
        play(2358720, 48, 250),
        play(1593500, 28, 450),
        play(233860, 40, 1100),
        play(105600, 55, 2200),
        play(268910, 12, 1700),
    ];
    let mut extra = Vec::new();
    // 25 more played bundle games, 1 to 15 hours each, years ago.
    for id in 500_000..500_025 {
        let app = filler(id, &mut rng);
        owned_games.push(OwnedGame {
            last_played: Some(QUIET - i64::from(400 + rng.next(2500)) * DAY),
            ..owned(id, &app.name, 60 + rng.next(14 * 60))
        });
        extra.push(app);
    }
    // Real unplayed gems, bought long ago (low app ids).
    for id in [
        632470u32, 753640, 1158310, 294100, 427520, 1903340, 1627720, 2050650, 632360, 1174180,
        255710, 394360,
    ] {
        let name = CATALOG.iter().find(|g| g.0 == id).unwrap().1;
        owned_games.push(owned(id, name, 0));
    }
    // 1,138 bundle games never really played: ten were sampled for 30
    // to 110 minutes years ago (so 60 games count as played), the rest
    // never launched. Their ids are above every real game's, like the
    // recent bundle keys they are.
    for id in 3_200_000..3_201_138 {
        let app = filler(id, &mut rng);
        let sampled = id % 114 == 0;
        let mut game = owned(id, &app.name, if sampled { 30 + rng.next(80) } else { 0 });
        if sampled {
            game.last_played = Some(QUIET - i64::from(700 + rng.next(1500)) * DAY);
        }
        owned_games.push(game);
        extra.push(app);
    }
    Persona {
        name: "HOARDER (1,200 games, 60 played)",
        owned: owned_games,
        extra_apps: extra,
        private: false,
    }
}

/// 300 games, about 180 played, across strategy, co-op shooters, RPGs.
fn varied() -> Persona {
    let mut rng = Lcg(99);
    let mut owned_games = vec![
        play(289070, 620, 30),
        play(394360, 480, 60),
        play(281990, 350, 120),
        play(255710, 210, 300),
        play(427520, 400, 14),
        play(526870, 150, 200),
        play(294100, 330, 45),
        play(548430, 190, 7),
        play(553850, 120, 3),
        play(730, 900, 400),
        play(271590, 160, 800),
        play(892970, 95, 500),
        play(105600, 130, 1500),
        play(1086940, 140, 100),
        play(292030, 110, 1300),
        play(620, 20, 2500),
        play(1426210, 15, 600),
        play(413150, 85, 250),
        play(632360, 60, 350),
        play(582010, 200, 700),
        play(1145360, 40, 420),
        play(1551360, 35, 380),
        play(489830, 180, 2100),
        play(377160, 70, 1600),
        play(1966720, 25, 280),
        play(739630, 30, 320),
        play(975370, 45, 150),
        play(1623730, 65, 210),
    ];
    owned_games[7].playtime_2weeks_minutes = 600;
    owned_games[8].playtime_2weeks_minutes = 420;
    let mut extra = Vec::new();
    for id in 600_000..600_152 {
        let app = filler(id, &mut rng);
        owned_games.push(OwnedGame {
            last_played: Some(QUIET - i64::from(100 + rng.next(3000)) * DAY),
            ..owned(id, &app.name, 20 + rng.next(25 * 60))
        });
        extra.push(app);
    }
    for id in [
        1245620u32, 632470, 753640, 1158310, 949230, 2050650, 504230, 367520,
    ] {
        let name = CATALOG.iter().find(|g| g.0 == id).unwrap().1;
        owned_games.push(owned(id, name, 0));
    }
    for id in 3_300_000..3_300_112 {
        let app = filler(id, &mut rng);
        owned_games.push(owned(id, &app.name, 0));
        extra.push(app);
    }
    Persona {
        name: "VARIED (300 games, 180 played)",
        owned: owned_games,
        extra_apps: extra,
        private: false,
    }
}

fn addict() -> Persona {
    let mut dota = play(570, 4000, 0);
    dota.playtime_2weeks_minutes = 2400;
    let owned_games = vec![
        dota,
        OwnedGame {
            ..owned(730, "Counter-Strike 2", 25)
        },
        owned(1172470, "Apex Legends", 12),
    ];
    Persona {
        name: "ADDICT (Dota 2, 4,000 h)",
        owned: owned_games,
        extra_apps: Vec::new(),
        private: false,
    }
}

fn newcomer() -> Persona {
    Persona {
        name: "NEW ACCOUNT (no games)",
        owned: Vec::new(),
        extra_apps: Vec::new(),
        private: false,
    }
}

fn private() -> Persona {
    let mut p = hoarder();
    p.name = "PRIVATE LIBRARY";
    p.private = true;
    p
}

/// Bundle filler is named after its archetype and its id.
fn is_filler(name: &str) -> bool {
    name.contains(" #")
}

/// How many backlog-only calls the hoarder makes: enough to examine
/// 1,154 backlog games at 240 lookups a call, and to be shown the best
/// of them eight at a time.
const BACKLOG_CALLS: u32 = 6;

fn backlog_only(limit: usize) -> RecommendRequest {
    RecommendRequest {
        sources: vec![RecommendationSource::Backlog],
        limit,
        ..RecommendRequest::default()
    }
}

fn print_profile(out: &mut String, profile: &TasteProfile) {
    let _ = writeln!(out, "  coverage: {:?}", profile.coverage);
    let _ = writeln!(out, "  likes:");
    for like in &profile.likes {
        let _ = writeln!(
            out,
            "    {:>5.2}  {:<28} {:?} games={} hours={} e.g. {:?}",
            like.score, like.name, like.kind, like.games, like.hours, like.examples
        );
    }
    let dislikes: Vec<_> = profile
        .dislikes
        .iter()
        .map(|d| (&d.name, d.score))
        .collect();
    let _ = writeln!(out, "  dislikes: {dislikes:?}");
    let defining: Vec<_> = profile
        .defining_games
        .iter()
        .map(|g| (&g.name, g.playtime_hours))
        .collect();
    let _ = writeln!(out, "  defining games: {defining:?}");
}

fn print_set(out: &mut String, title: &str, set: &RecommendationSet) {
    let _ = writeln!(out, "  -- {title}");
    for item in &set.items {
        let _ = writeln!(
            out,
            "    {:>3}  {:<44} [{:?}]",
            item.score, item.game.name, item.source
        );
        for reason in &item.reasons {
            let _ = writeln!(out, "           + {reason}");
        }
        for caution in &item.cautions {
            let _ = writeln!(out, "           ! {caution}");
        }
    }
    for excluded in &set.excluded {
        let _ = writeln!(
            out,
            "    excluded: {} ({}) {:?}",
            excluded.name, excluded.reason, excluded.memory_id
        );
    }
    for caveat in &set.caveats {
        let _ = writeln!(out, "    caveat: {caveat}");
    }
}

/// What one persona is told, for the assertions and for the report.
struct Answers {
    world: World,
    default: RecommendationSet,
    backlog: RecommendationSet,
}

impl Answers {
    fn rank(set: &RecommendationSet, name: &str) -> Option<usize> {
        set.items.iter().position(|item| item.game.name == name)
    }
}

/// Asks everything a user would ask and writes the answers down.
async fn run(file: &str, p: Persona, advice_on: &[u32]) -> Answers {
    let mut out = String::new();
    let _ = writeln!(out, "==================== {} ====================", p.name);
    let world = world_for(&p);
    let user: SteamId = player();
    match world
        .advisor
        .taste_profile(user, AnalysisDepth::Full, &NoProgress)
        .await
    {
        Ok(profile) => print_profile(&mut out, &profile),
        Err(error) => {
            let _ = writeln!(out, "  taste profile: ERROR {error}");
        }
    }
    let default = world.recommend(&RecommendRequest::default()).await;
    print_set(&mut out, "recommend (default request, limit 8)", &default);
    // The same question again, without what the first answer logged, so
    // that both lists are what a first-time asker sees.
    world.advisor.forget_everything(user).await.unwrap();
    let backlog = world.recommend(&backlog_only(25)).await;
    print_set(&mut out, "recommend (backlog only, limit 25)", &backlog);
    let _ = writeln!(out, "  -- buy advice");
    for id in advice_on {
        let advice = world.advice(*id).await;
        let _ = writeln!(
            out,
            "    {:<40} {:?} / {:?}  fit {:?}",
            advice.game.name,
            advice.verdict,
            advice.confidence,
            advice.taste.as_ref().map(|t| t.score)
        );
        for factor in &advice.factors {
            let _ = writeln!(
                out,
                "           {:?} w{} {}",
                factor.direction, factor.weight, factor.detail
            );
        }
        for missing in &advice.missing {
            let _ = writeln!(out, "           missing: {missing}");
        }
    }
    match world.advisor.deals(user, &DealRequest::default()).await {
        Ok(deals) => {
            let _ = writeln!(out, "  -- deals");
            for deal in deals.items.iter().take(8) {
                let _ = writeln!(
                    out,
                    "    {:>3}  {:<40} taste={:?} {:?}",
                    deal.deal_score, deal.game.name, deal.taste_score, deal.reasons
                );
                for caution in &deal.cautions {
                    let _ = writeln!(out, "           ! {caution}");
                }
            }
            for excluded in &deals.excluded {
                let _ = writeln!(out, "    excluded: {} ({})", excluded.name, excluded.reason);
            }
            for caveat in &deals.caveats {
                let _ = writeln!(out, "    caveat: {caveat}");
            }
        }
        Err(error) => {
            let _ = writeln!(out, "  deals: ERROR {error}");
        }
    }
    match world.advisor.wishlist(user, 10).await {
        Ok(view) => {
            let _ = writeln!(out, "  -- wishlist");
            for entry in &view.items {
                let _ = writeln!(
                    out,
                    "    {:<40} taste={:?} blocked={:?}",
                    entry.game.name, entry.taste_score, entry.blocked_reason
                );
            }
            for caveat in &view.caveats {
                let _ = writeln!(out, "    caveat: {caveat}");
            }
        }
        Err(error) => {
            let _ = writeln!(out, "  wishlist: ERROR {error}");
        }
    }
    println!("{out}");
    if let Some(dir) = std::env::var_os("PERSONA_REPORT_DIR") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), &out).unwrap();
    }
    Answers {
        world,
        default,
        backlog,
    }
}

/// A souls-like, RPG and roguelike player who buys every bundle: the
/// library is 95% noise, and the answer must not be.
#[tokio::test]
async fn the_hoarder_is_shown_sequels_and_genre_matches_not_bundle_filler() {
    let answers = run(
        "hoarder.txt",
        hoarder(),
        &[1627720, 2195250, 3100020, 1030300, 949230, 2420110, 1426210],
    )
    .await;
    let world = &answers.world;

    // Fit separates what this player plays from what merely shares the
    // tags every game has.
    let shovelware = world.fit(3100020).await; // Action, Adventure, Indie, Singleplayer, Casual, 2D
    let silksong = world.fit(1030300).await; // sequel to a 70-hour favourite
    let fc25 = world.fit(2195250).await; // football
    let it_takes_two = world.fit(1426210).await; // co-op only
    let hades_two = world.fit(1145350).await; // roguelike with the tags of what they play
    let lies_of_p = world.fit(1627720).await; // souls-like
    println!(
        "fit: shovelware {shovelware}, Silksong {silksong}, EA FC 25 {fc25}, It Takes Two {it_takes_two}, Hades II {hades_two}, Lies of P {lies_of_p}"
    );
    assert!(
        silksong >= shovelware + 20,
        "Silksong {silksong}, shovelware {shovelware}"
    );
    assert!(silksong >= 75 && lies_of_p >= 85, "{silksong} {lies_of_p}");
    assert!(
        hades_two >= it_takes_two + 15,
        "Hades II {hades_two}, It Takes Two {it_takes_two}"
    );
    assert!(fc25 <= 40, "a football game is no fit: {fc25}");
    assert!(shovelware <= 60, "generic tags prove nothing: {shovelware}");

    // The default list: known favourites' kin first, and no bundle
    // filler crowding out the real games.
    let default = &answers.default;
    let names: Vec<&str> = default.items.iter().map(|i| i.game.name.as_str()).collect();
    assert_eq!(names.len(), 8, "{names:?}");
    let filler = names.iter().filter(|name| is_filler(name)).count();
    assert!(filler <= 2, "bundle filler in the default list: {names:?}");
    assert!(
        !is_filler(names[0]) && !is_filler(names[1]) && !is_filler(names[2]),
        "{names:?}"
    );
    for wanted in ["Hades II", "Hollow Knight: Silksong"] {
        assert!(names.contains(&wanted), "{wanted} missing from {names:?}");
    }
    let rank = |name: &str| Answers::rank(default, name);
    if let (Some(co_op), Some(hades)) = (rank("It Takes Two"), rank("Hades II")) {
        assert!(hades < co_op, "{names:?}");
    }
    assert!(
        !names.contains(&"Generic Shovelware Quest") && !names.contains(&"EA SPORTS FC 25"),
        "{names:?}"
    );

    // The backlog: twelve real unplayed games among 1,138 bundle keys,
    // far more than one request may look up. The catalog keeps what it
    // fetched, so every call spends its lookups on games that were never
    // examined and ranks everything examined so far. The answer says how
    // far it has come, and a handful of calls later (on the same day:
    // nothing here waits for the calendar) the whole backlog has been
    // examined and stays examined. By then the unplayed souls-like, the
    // two RPGs and the exploration game have all been shown, and nothing
    // was shown twice.
    assert!(
        answers.backlog.caveats.iter().any(|c| c.contains(
            "backlog games have been examined so far; the rest will be examined over the next calls"
        )),
        "the answer says how much of the backlog it has examined: {:?}",
        answers.backlog.caveats
    );
    let world = world_for(&hoarder());
    let per_call = AdvisorConfig::default().candidate_cap as u64;
    let mut report = String::new();
    let mut shown: Vec<String> = Vec::new();
    let mut examined = 0;
    let mut calls_to_complete = None;
    for call in 1..=BACKLOG_CALLS {
        let before = world.steam.upstream_lookups.load(Ordering::SeqCst);
        let set = world.recommend(&backlog_only(8)).await;
        let lookups = world.steam.upstream_lookups.load(Ordering::SeqCst) - before;
        let coverage = set.backlog.expect("a backlog request reports its coverage");
        let now: Vec<String> = set.items.iter().map(|i| i.game.name.clone()).collect();
        let _ = writeln!(
            report,
            "  call {call}: examined {} of {}, {lookups} lookups: {now:?}",
            coverage.examined, coverage.total
        );
        assert_eq!(coverage.total, 1_154, "the backlog of this library");
        assert!(coverage.examined >= examined, "coverage never shrinks");
        examined = coverage.examined;
        // Upstream work per call stays bounded: the played games once,
        // then at most the candidate cap.
        let evidence = if call == 1 { 60 } else { 0 };
        assert!(
            lookups <= per_call + evidence,
            "call {call} made {lookups} lookups"
        );
        let stated = set
            .caveats
            .iter()
            .any(|c| c.contains("backlog games have been examined so far"));
        assert_eq!(
            stated,
            coverage.examined < coverage.total,
            "partial coverage is stated, complete coverage is not: {:?}",
            set.caveats
        );
        if coverage.examined == coverage.total && calls_to_complete.is_none() {
            calls_to_complete = Some(call);
        }
        assert!(
            now.iter().all(|name| !shown.contains(name)),
            "call {call} repeats an earlier one: {now:?}"
        );
        shown.extend(now);
    }
    println!("backlog, call by call:\n{report}");
    if let Some(dir) = std::env::var_os("PERSONA_REPORT_DIR") {
        let file = std::path::PathBuf::from(dir).join("hoarder_backlog_calls.txt");
        std::fs::write(file, &report).unwrap();
    }
    assert_eq!(
        calls_to_complete,
        Some(5),
        "1,154 games at 240 lookups a call:\n{report}"
    );
    for wanted in [
        "Lies of P",
        "Disco Elysium",
        "Outer Wilds",
        "Clair Obscur: Expedition 33",
    ] {
        assert!(
            shown.iter().any(|name| name == wanted),
            "{wanted} was not shown in {BACKLOG_CALLS} calls:\n{report}"
        );
    }

    // Advice follows the fit: wait or buy for the souls-like, never
    // "buy now" for the shovelware at 90% off.
    assert_ne!(world.advice(3100020).await.verdict, Verdict::BuyNow);
    assert_eq!(world.advice(2195250).await.verdict, Verdict::Skip);
}

/// Civilization, Hearts of Iron, Stellaris, Factorio and RimWorld with
/// hundreds of hours each, co-op shooters on the side, 150 bundle games
/// played for a few hours.
#[tokio::test]
async fn the_grand_strategy_player_finds_crusader_kings_in_the_backlog() {
    let answers = run(
        "grand_strategy.txt",
        varied(),
        &[1158310, 2195250, 3100020, 2001120, 1627720],
    )
    .await;
    let world = &answers.world;

    // Owned, never launched, by the studio of two 350-hour favourites
    // and in their genre: the obvious pick.
    let backlog: Vec<&str> = answers
        .backlog
        .items
        .iter()
        .map(|i| i.game.name.as_str())
        .collect();
    let rank = Answers::rank(&answers.backlog, "Crusader Kings III");
    assert!(
        rank.is_some_and(|rank| rank < 3),
        "Crusader Kings III at {rank:?} of {backlog:?}"
    );
    let ahead: Vec<&str> = backlog.iter().take(rank.unwrap_or(0)).copied().collect();
    assert!(
        ahead.iter().all(|name| !is_filler(name)),
        "bundle filler ahead of Crusader Kings III: {ahead:?}"
    );
    for (list, items) in [
        ("default", &answers.default.items),
        ("backlog", &answers.backlog.items),
    ] {
        let top: Vec<&str> = items.iter().take(8).map(|i| i.game.name.as_str()).collect();
        assert!(
            top.iter().all(|name| {
                !name.starts_with("Hidden Object")
                    && !name.starts_with("Tower Defense")
                    && !name.starts_with("Visual Novel")
                    && !name.starts_with("Walking Sim")
            }),
            "{list}: filler of genres this player never touches: {top:?}"
        );
    }
    assert!(
        Answers::rank(&answers.default, "Crusader Kings III").is_some_and(|rank| rank < 5),
        "{:?}",
        answers
            .default
            .items
            .iter()
            .map(|i| &i.game.name)
            .collect::<Vec<_>>()
    );

    let ck3 = world.fit(1158310).await;
    let shovelware = world.fit(3100020).await;
    let fc25 = world.fit(2195250).await;
    println!("fit: CK3 {ck3}, shovelware {shovelware}, EA FC 25 {fc25}");
    assert!(ck3 >= 80, "{ck3}");
    assert!(
        ck3 >= shovelware + 20 && ck3 >= fc25 + 20,
        "{ck3} {shovelware} {fc25}"
    );
}

/// 4,000 hours of Dota 2 and nothing else worth mentioning.
#[tokio::test]
async fn one_game_played_for_thousands_of_hours_is_a_narrow_taste_not_none() {
    let answers = run("one_game.txt", addict(), &[2767030, 1086940]).await;
    let world = &answers.world;

    let profile = world.taste().await;
    assert!(
        profile.likes.iter().any(|l| l.name == "MOBA"),
        "{:?}",
        profile.likes
    );
    let caveats = &answers.default.caveats;
    assert!(
        caveats.iter().all(|c| !c.contains("Too few played games")),
        "{caveats:?}"
    );
    assert!(
        answers.default.caveats.iter().any(|c| c.contains("narrow")),
        "{:?}",
        answers.default.caveats
    );
    // A free hero shooter shares "competitive team game" with Dota; a
    // 100-hour story RPG shares nothing, and the engine does not pretend.
    let rivals = world.advice(2767030).await;
    assert_eq!(rivals.verdict, Verdict::Free);
    let baldur = world.advice(1086940).await;
    assert_ne!(baldur.verdict, Verdict::BuyNow, "{baldur:#?}");
}

/// A new account: no evidence, so popularity and reviews decide, and the
/// answer says so.
#[tokio::test]
async fn a_new_account_gets_well_reviewed_games_and_is_told_why() {
    let answers = run("new_account.txt", newcomer(), &[1086940, 2195250]).await;
    let names: Vec<&str> = answers
        .default
        .items
        .iter()
        .map(|i| i.game.name.as_str())
        .collect();
    assert!(!names.is_empty());
    assert!(
        !names.contains(&"EA SPORTS FC 25") && !names.contains(&"Generic Shovelware Quest"),
        "badly reviewed games are not a default: {names:?}"
    );
    assert!(
        answers
            .default
            .caveats
            .iter()
            .any(|c| c.contains("too small to infer taste")),
        "{:?}",
        answers.default.caveats
    );
    let advice = answers.world.advice(1086940).await;
    assert!(advice.taste.is_none());
    assert!(advice.confidence < Confidence::High);
    assert_ne!(
        advice.verdict,
        Verdict::BuyNow,
        "nothing is known about the player"
    );
}

/// A private profile: the store still answers, the personal parts are
/// said to be unknown.
#[tokio::test]
async fn a_private_library_is_answered_from_the_store_alone() {
    let answers = run("private_library.txt", private(), &[1245620]).await;
    assert!(
        answers
            .default
            .caveats
            .iter()
            .any(|c| c.contains("library is private")),
        "{:?}",
        answers.default.caveats
    );
    assert!(
        answers
            .default
            .items
            .iter()
            .all(|i| i.source != RecommendationSource::Backlog)
    );
    // The player owns ELDEN RING (310 hours); with a private library the
    // engine cannot know, and says that instead of advising to buy it.
    let advice = answers.world.advice(1245620).await;
    assert_ne!(advice.verdict, Verdict::BuyNow);
    assert!(
        advice
            .missing
            .iter()
            .any(|m| m.starts_with("Ownership could not be checked")),
        "{:?}",
        advice.missing
    );
}
