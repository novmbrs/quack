//! Facts under the freshness rules of §2: the caches while they are exact,
//! Discord REST otherwise.
//!
//! The guild cache answers for a server only while the gateway is connected
//! and the server has loaded since the last `READY`; member permissions require
//! REST without the Guild Members intent. "Absent" always comes from Discord and is
//! never cached. Accounts come from the account cache (for 24 hours after
//! their last sighting), else REST. These are the fact reads of the engine's
//! `Discord` port.

use std::sync::{Arc, OnceLock};

pub use quack_core::discord::{Fresh, Membership};
use quack_core::ids::{AccountId, ChannelId, GuildId, MemberId};
use quack_core::permissions::{AccountFacts, ChannelFacts, GuildFacts, MemberFacts};
use time::OffsetDateTime;

use crate::cache::{GuildCache, MemberCache};
use crate::model::Channel;
use crate::permissions::{channel_facts, member_facts};
use crate::rest::{DiscordClient, Outcome, RefusalKind};

/// Reads server, member, and channel facts from the caches or REST.
/// Cheap to clone.
#[derive(Clone, Debug)]
pub struct Facts {
    client: DiscordClient,
    guilds: Arc<GuildCache>,
    members: Arc<MemberCache>,
    quack: Arc<OnceLock<AccountId>>,
}

impl Facts {
    /// Facts over this client and these caches (the ones the gateway
    /// feeds).
    pub fn new(client: DiscordClient, guilds: Arc<GuildCache>, members: Arc<MemberCache>) -> Self {
        Self {
            client,
            guilds,
            members,
            quack: Arc::new(OnceLock::new()),
        }
    }

    /// The REST client.
    pub const fn client(&self) -> &DiscordClient {
        &self.client
    }

    /// Quack's own account: from `READY`, else `GET /users/@me` (once).
    pub async fn quack_id(&self) -> Outcome<AccountId> {
        if let Some(id) = self.guilds.quack_id().or_else(|| self.quack.get().copied()) {
            return Outcome::Done(id);
        }
        self.client.current_user().await.map(|me| {
            let _ = self.quack.set(me.id);
            me.id
        })
    }

    /// Accounts by id, in the order asked: the cached ones, and the rest
    /// with one [`DiscordClient::accounts`] read, whose answers refresh the
    /// cache unless a newer sighting arrived during the read. Unknown users are left out; any other failure is returned.
    /// At most [`ACCOUNTS_MAX`](crate::rest::ACCOUNTS_MAX) uncached ids are
    /// read.
    pub async fn accounts(&self, ids: &[AccountId]) -> Outcome<Vec<AccountFacts>> {
        let cache = self.members.accounts();
        let mut found = Vec::with_capacity(ids.len());
        let mut missing = Vec::new();
        for id in ids {
            match cache.get(*id) {
                Some(account) => found.push(account),
                None => missing.push(*id),
            }
        }
        if !missing.is_empty() {
            let started = std::time::Instant::now();
            match self.client.accounts(&missing).await.into_result() {
                Ok(read) => {
                    for account in read {
                        cache.put(account.clone(), started);
                        found.push(account);
                    }
                }
                Err(failure) => return failure,
            }
        }
        found.sort_by_key(|a| ids.iter().position(|id| *id == a.id));
        Outcome::Done(found)
    }

    /// A server's owner, MFA level, roles, and Quack's own member.
    pub async fn guild_facts(&self, guild: GuildId) -> Outcome<GuildFacts> {
        let now = OffsetDateTime::now_utc();
        if let Some(facts) = self.guilds.guild_facts(guild, now) {
            return Outcome::Done(facts);
        }
        let quack = match self.quack_id().await.into_result() {
            Ok(quack) => quack,
            Err(failure) => return failure,
        };
        self.client.guild_facts(guild, quack, now).await
    }

    /// One member of a server with permissions computed from the server's
    /// facts. `Absent` only for Discord's 404 Unknown Member; a REST answer
    /// refreshes the member cache.
    pub async fn member(
        &self,
        guild: GuildId,
        member: MemberId,
        fresh: Fresh,
    ) -> Outcome<Membership> {
        let facts = match self.guild_facts(guild).await.into_result() {
            Ok(facts) => facts,
            Err(failure) => return failure,
        };
        let now = OffsetDateTime::now_utc();
        if crate::gateway::INTENTS.contains(twilight_gateway::Intents::GUILD_MEMBERS)
            && fresh == Fresh::Cached
            && let Some(cached) = self
                .members
                .get(guild, member, self.guilds.is_trusted(guild))
        {
            return Outcome::Done(Membership::Present(member_facts(&facts, &cached, now)));
        }
        let since = self.members.revision(guild);
        self.client.member(guild, member).await.map(|found| {
            let Some(found) = found else {
                self.members.remove_rest(guild, member, since);
                return Membership::Absent;
            };
            let present = member_facts(&facts, &found, now);
            self.members.put_rest(guild, found, since);
            Membership::Present(present)
        })
    }

    /// Members whose username or nickname starts with `query` (at most
    /// `limit`), with permissions computed from the server's facts. Always
    /// REST; the answers refresh the member cache.
    pub async fn search_members(
        &self,
        guild: GuildId,
        query: &str,
        limit: u16,
    ) -> Outcome<Vec<MemberFacts>> {
        let facts = match self.guild_facts(guild).await.into_result() {
            Ok(facts) => facts,
            Err(failure) => return failure,
        };
        let now = OffsetDateTime::now_utc();
        let since = self.members.revision(guild);
        self.client
            .search_members(guild, query, limit)
            .await
            .map(|found| {
                found
                    .into_iter()
                    .map(|m| {
                        let present = member_facts(&facts, &m, now);
                        self.members.put_rest(guild, m, since);
                        present
                    })
                    .collect()
            })
    }

    /// One channel or thread of a server with Quack's permissions in it;
    /// `None` when Discord says it doesn't exist (404 Unknown Channel) or it
    /// belongs to another server.
    pub async fn channel_facts(
        &self,
        guild: GuildId,
        channel: ChannelId,
    ) -> Outcome<Option<ChannelFacts>> {
        let now = OffsetDateTime::now_utc();
        if let Some(Some(found)) = self.guilds.channel_facts(guild, channel, now) {
            return Outcome::Done(Some(found));
        }
        let facts = match self.guild_facts(guild).await.into_result() {
            Ok(facts) => facts,
            Err(failure) => return failure,
        };
        let found = match self.rest_channel(guild, channel).await.into_result() {
            Ok(Some(found)) => found,
            Ok(None) => return Outcome::Done(None),
            Err(failure) => return failure,
        };
        let parent = match found.parent_id.filter(|_| found.is_thread()) {
            Some(parent) => match self.rest_channel(guild, parent).await.into_result() {
                Ok(parent) => parent,
                Err(failure) => return failure,
            },
            None => None,
        };
        Outcome::Done(Some(channel_facts(&facts, &found, parent.as_ref(), now)))
    }

    /// Every channel of a server (not threads) with Quack's permissions.
    pub async fn guild_channels(&self, guild: GuildId) -> Outcome<Vec<ChannelFacts>> {
        let now = OffsetDateTime::now_utc();
        if let Some(channels) = self.guilds.guild_channels(guild, now) {
            return Outcome::Done(channels);
        }
        let facts = match self.guild_facts(guild).await.into_result() {
            Ok(facts) => facts,
            Err(failure) => return failure,
        };
        self.client.guild_channels(guild).await.map(|channels| {
            channels
                .iter()
                .filter(|c| !c.is_thread())
                .map(|c| channel_facts(&facts, c, None, now))
                .collect()
        })
    }

    /// `GET /channels/{id}`, with Unknown Channel and another server's
    /// channel as `None`.
    async fn rest_channel(&self, guild: GuildId, channel: ChannelId) -> Outcome<Option<Channel>> {
        match self.client.channel(channel).await {
            Outcome::Refused(r) if r.kind == RefusalKind::UnknownChannel => Outcome::Done(None),
            other => other.map(|c| (c.guild_id == Some(guild)).then_some(c)),
        }
    }
}

#[cfg(test)]
mod tests;
