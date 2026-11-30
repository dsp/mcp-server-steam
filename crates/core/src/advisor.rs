//! The application service: everything the MCP layer can ask for.
//!
//! [`Advisor`] is the seam between protocol and domain. The MCP server
//! holds an `Arc<dyn Advisor>` and maps each tool onto one method here; it
//! never talks to Steam or storage directly. That keeps transports,
//! authentication and presentation out of the domain, and lets the tool
//! layer be tested against a stub.
//!
//! Every method takes the acting user explicitly. Implementations must
//! scope all personal data (library, wishlist, memories) to that user.

use async_trait::async_trait;

use crate::Result;
use crate::ids::{AppId, SteamId};
use crate::memory::{Memory, MemoryFilter, MemoryId, MemoryPatch, NewMemory, SavedMemory};
use crate::output::{
    AdviceSet, DealRequest, DealSet, GameCard, GameReport, LibraryPage, LibraryQuery,
    ProfileOverview, RecentActivity, RecommendRequest, RecommendationSet, TasteProfile,
    WishlistView,
};

/// How thoroughly to analyse a library.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AnalysisDepth {
    /// The most played games only, served from cache where possible.
    /// Fast enough for an interactive tool call.
    #[default]
    Quick,
    /// Every played game. May take a while on large libraries, so the MCP
    /// layer runs it as a task when the client supports tasks.
    Full,
}

/// Receives progress of a long operation. Implementations must be cheap
/// and must not block.
pub trait ProgressSink: Send + Sync {
    /// `done` of `total` units are finished; `message` says what is happening.
    fn report(&self, done: u64, total: u64, message: &str);
}

/// A sink that discards progress.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProgress;

impl ProgressSink for NoProgress {
    fn report(&self, _done: u64, _total: u64, _message: &str) {}
}

/// Everything the MCP layer can ask of the domain.
#[async_trait]
pub trait Advisor: Send + Sync {
    /// Who the user is, headline library numbers and their top games.
    /// Succeeds for private libraries, with `library_private` set.
    async fn profile(&self, user: SteamId) -> Result<ProfileOverview>;

    /// One page of the user's library.
    async fn library(&self, user: SteamId, query: &LibraryQuery) -> Result<LibraryPage>;

    /// What the user played lately.
    async fn recent_activity(&self, user: SteamId) -> Result<RecentActivity>;

    /// The user's taste, from play history and memories.
    async fn taste_profile(
        &self,
        user: SteamId,
        depth: AnalysisDepth,
        progress: &dyn ProgressSink,
    ) -> Result<TasteProfile>;

    /// Store search. Cards carry ownership and wishlist state of `user`.
    async fn search_games(&self, user: SteamId, term: &str, limit: usize) -> Result<Vec<GameCard>>;

    /// Everything about one game in relation to the user.
    ///
    /// [`crate::Error::NotFound`] only when the store was asked and has
    /// no page for the app. When the store could not be asked, the error
    /// is the transient one (never "not found"), naming the app.
    async fn game(&self, user: SteamId, app: AppId) -> Result<GameReport>;

    /// Buy advice for one or more games, in the order given.
    ///
    /// Every requested game is answered for: with advice, or under
    /// [`AdviceSet::unanswered`] with the reason (no store page, or not
    /// loaded right now). The call fails only when no requested game has
    /// a page: with [`crate::Error::NotFound`] when the store has none
    /// of them, with the transient error when it could not be asked.
    async fn buy_advice(&self, user: SteamId, apps: &[AppId]) -> Result<AdviceSet>;

    /// The user's wishlist with current prices, best deals first.
    async fn wishlist(&self, user: SteamId, limit: usize) -> Result<WishlistView>;

    /// Current discounts worth the user's attention.
    async fn deals(&self, user: SteamId, request: &DealRequest) -> Result<DealSet>;

    /// Ranked recommendations with reasons. Logs what was shown so later
    /// calls can avoid repeats.
    async fn recommend(
        &self,
        user: SteamId,
        request: &RecommendRequest,
        progress: &dyn ProgressSink,
    ) -> Result<RecommendationSet>;

    /// Saves a memory. For game feedback the implementation fills in the
    /// canonical game name from the store.
    async fn remember(&self, user: SteamId, memory: NewMemory) -> Result<SavedMemory>;

    /// Lists memories, newest first.
    async fn memories(&self, user: SteamId, filter: &MemoryFilter) -> Result<Vec<Memory>>;

    /// Changes a memory; `Ok(None)` when the id does not exist.
    async fn update_memory(
        &self,
        user: SteamId,
        id: &MemoryId,
        patch: MemoryPatch,
    ) -> Result<Option<Memory>>;

    /// Deletes a memory; returns it if it existed.
    async fn forget(&self, user: SteamId, id: &MemoryId) -> Result<Option<Memory>>;

    /// Deletes every memory and the recommendation log of the user.
    async fn forget_everything(&self, user: SteamId) -> Result<u64>;
}
