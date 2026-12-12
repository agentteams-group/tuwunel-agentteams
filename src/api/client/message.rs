use std::collections::HashMap;

use axum::{extract::State, http::Uri};
use futures::{FutureExt, Stream, StreamExt, TryFutureExt, pin_mut, stream};
use ruma::{
	DeviceId, EventId, OwnedEventId, OwnedUserId, RoomId, UInt, UserId,
	api::{
		Direction,
		client::{filter::RoomEventFilter, message::get_message_events},
	},
	events::{
		AnyStateEvent, StateEventType, TimelineEventType, TimelineEventType::*,
		relation::RelationType,
	},
	serde::Raw,
};
use serde::Deserialize;
use tuwunel_core::{
	Err, Result, at, err, ref_at,
	smallvec::SmallVec,
	utils::{
		BoolExt, IterStream, ReadyExt,
		math::usize_from_ruma_bounded,
		result::LogErr,
		stream::{BroadbandExt, TryIgnore, WidebandExt},
	},
};
use tuwunel_matrix::{
	PduId,
	event::{Event, Matches},
	pdu::{PduCount, PduEvent},
};
use tuwunel_service::{
	Services,
	rooms::{
		lazy_loading,
		lazy_loading::{Options, Witness},
		short::ShortRoomId,
		timeline::PdusIterItem,
	},
};

use super::visibility_filter;
use crate::Ruma;

/// Shared inputs for [`get_messages`], the pagination core behind both the
/// client-server `/messages` route and the admin room-messages endpoint.
pub struct MessagesArgs<'a> {
	/// Room whose timeline is paginated.
	pub room_id: &'a RoomId,

	/// User requesting the timeline page.
	pub sender_user: &'a UserId,

	/// Requesting device used for lazy-loading membership state.
	pub sender_device: Option<&'a DeviceId>,

	/// Optional starting pagination token.
	pub from: Option<&'a str>,

	/// Optional stopping pagination token.
	pub to: Option<&'a str>,

	/// Direction in which to paginate the timeline.
	pub dir: Direction,

	/// Requested maximum number of returned timeline events.
	pub limit: Option<UInt>,

	/// Filter for timeline events and membership state.
	pub filter: &'a RoomEventFilter,

	/// Only for AgentTeams history recovery. Edits must predate this input.
	pub history_before: Option<PduCount>,

	/// Skip superseded edits while keeping the latest edit in the timeline.
	pub collapse_edits: bool,

	/// Skip the room-visibility gate and the per-event visibility and ignore
	/// filters, for admin callers that see all history.
	pub bypass_visibility: bool,
}

/// list of safe and common non-state events to ignore if the user is ignored.
/// MUST be sorted by `TimelineEventType::event_type_str()` for `binary_search`.
const IGNORED_MESSAGE_TYPES: &[TimelineEventType] = &[
	CallInvite,           // m.call.invite
	KeyVerificationStart, // m.key.verification.start
	Location,             // m.location
	PollStart,            // m.poll.start
	Reaction,             // m.reaction
	RoomEncrypted,        // m.room.encrypted
	RoomMessage,          // m.room.message
	Sticker,              // m.sticker
	Audio,                // org.matrix.msc1767.audio
	Emote,                // org.matrix.msc1767.emote
	File,                 // org.matrix.msc1767.file
	Image,                // org.matrix.msc1767.image
	Video,                // org.matrix.msc1767.video
	Voice,                // org.matrix.msc3245.voice.v2
	UnstablePollStart,    // org.matrix.msc3381.poll.start
	Beacon,               // org.matrix.msc3672.beacon
	CallNotify,           // org.matrix.msc4075.call.notify
];

/// MSC3440 `related_by_rel_types` entries, typed at the compare boundary.
type RelTypes = SmallVec<[RelationType; 1]>;

const LIMIT_MAX: usize = 1000;
const LIMIT_DEFAULT: usize = 10;

/// # `GET /_matrix/client/r0/rooms/{roomId}/messages`
///
/// Allows paginating through room history.
///
/// - Only works if the user is joined (TODO: always allow, but only show events
///   where the user was joined, depending on `history_visibility`)
pub(crate) async fn get_message_events_route(
	State(services): State<crate::State>,
	uri: Uri,
	body: Ruma<get_message_events::v3::Request>,
) -> Result<get_message_events::v3::Response> {
	let query = timeline_query(&uri)?;
	let history_before = if let Some(anchor) = query.history_before {
		if !matches!(body.dir, Direction::Backward) {
			return Err!(Request(InvalidParam("History recovery requires dir=b")));
		}
		let (id, _) = super::context::resolve_base_event(
			&services,
			&body.room_id,
			&anchor,
			body.sender_user(),
			false,
		)
		.await?;
		Some(id.pdu_count())
	} else {
		None
	};
	get_messages(&services, MessagesArgs {
		room_id: &body.room_id,
		sender_user: body.sender_user(),
		sender_device: body.sender_device.as_deref(),
		from: body.from.as_deref(),
		to: body.to.as_deref(),
		dir: body.dir,
		limit: Some(body.limit),
		filter: &body.filter,
		history_before,
		collapse_edits: query
			.collapse_edits
			.unwrap_or(matches!(body.dir, Direction::Backward)),
		bypass_visibility: false,
	})
	.await
}

/// Paginates a room's timeline, applying the request filter and (unless
/// `bypass_visibility`) the per-user visibility and ignore filters.
///
/// Powers the client-server `/messages` route and its admin bypass twin.
pub async fn get_messages(
	services: &Services,
	args: MessagesArgs<'_>,
) -> Result<get_message_events::v3::Response> {
	let MessagesArgs {
		room_id,
		sender_user,
		sender_device,
		from,
		to,
		dir,
		limit,
		filter,
		history_before,
		collapse_edits,
		bypass_visibility,
	} = args;

	if !services.metadata.exists(room_id).await {
		return Err!(Request(Forbidden("Room does not exist to this server")));
	}

	if !bypass_visibility
		&& !services
			.state_accessor
			.user_can_see_room(sender_user, room_id)
			.await
	{
		return Err!(Request(Forbidden("You don't have permission to view this room.")));
	}

	let from: PduCount = from
		.map(str::parse)
		.transpose()
		.map_err(|_| err!(Request(InvalidParam("Invalid `from` token."))))?
		.unwrap_or_else(|| match dir {
			| Direction::Forward => PduCount::min(),
			| Direction::Backward => PduCount::max(),
		});

	let from = history_before.map_or(from, |anchor| from.min(anchor));
	let to: Option<PduCount> = to
		.map(str::parse)
		.transpose()
		.map_err(|_| err!(Request(InvalidParam("Invalid `to` token."))))?;

	let limit = limit
		.map_or(LIMIT_DEFAULT, |limit| usize_from_ruma_bounded(limit, LIMIT_DEFAULT, LIMIT_MAX));

	if matches!(dir, Direction::Backward) {
		services
			.timeline
			.backfill_if_required(room_id, from)
			.await
			.log_err()
			.ok();
	}

	// An edit arriving after this scan starts must not suppress its predecessor.
	let edits = EditFilter::new(
		services,
		sender_user,
		collapse_edits && history_before.is_none(),
		to.filter(|_| matches!(dir, Direction::Forward)),
	);
	let it = match dir {
		| Direction::Forward => services
			.timeline
			.pdus(Some(sender_user), room_id, Some(from))
			.ignore_err()
			.left_stream(),

		| Direction::Backward => services
			.timeline
			.pdus_rev(Some(sender_user), room_id, Some(from))
			.ignore_err()
			.right_stream(),
	};

	let encrypted = services
		.state_accessor
		.is_encrypted_room(room_id)
		.await;

	let shortroomid = services.short.get_shortroomid(room_id).await?;
	let mut scanned = None;
	let reached_to = |count: PduCount| {
		to.is_some_and(|to| match dir {
			| Direction::Forward => count >= to,
			| Direction::Backward => count <= to,
		})
	};

	let events = it
		.inspect(|(count, _)| scanned = Some(*count))
		.ready_take_while(|(count, _)| !reached_to(*count))
		.ready_filter_map(|item| event_filter(item, filter, history_before.is_some()));
	let events: Vec<_> = edits
		.apply(events)
		.wide_filter_map(|item| related_by_filter(services, shortroomid, filter, item))
		.wide_filter_map(|item| event_filters(services, sender_user, item, bypass_visibility))
		.take(limit)
		.wide_then(|item| add_membership_unsigned(services, item, sender_user, encrypted))
		.wide_then(async |(count, pdu)| {
			let pdu = services
				.pdu_metadata
				.bundle_for_timeline(sender_user, pdu, history_before)
				.await;

			(count, pdu)
		})
		.collect()
		.await;

	let lazy_loading_context = lazy_loading::Context {
		user_id: sender_user,
		device_id: sender_device,
		room_id,
		token: Some(from.into_unsigned()),
		options: Some(&filter.lazy_load_options),
		mode: lazy_loading::Mode::Update,
	};

	let witness = filter
		.lazy_load_options
		.is_enabled()
		.then_async(|| lazy_loading_witness(services, &lazy_loading_context, events.iter()));

	let state = witness
		.map(Option::into_iter)
		.map(|option| option.flat_map(Witness::into_iter))
		.map(IterStream::stream)
		.into_stream()
		.flatten()
		.broad_filter_map(async |user_id| {
			get_member_event(services, sender_user, room_id, &user_id).await
		})
		.collect()
		.await;

	// `inspect` records the rejected boundary item, distinguishing a `to` stop
	// from stream exhaustion.
	let stopped_at_to = scanned.is_some_and(reached_to);
	let exhausted = matches!(dir, Direction::Backward) && events.len() < limit && !stopped_at_to;
	let next_token = if exhausted {
		scanned.filter(|_| history_before.is_none() && !collapse_edits)
	} else {
		events.last().map(at!(0))
	};

	let chunk = events
		.into_iter()
		.map(at!(1))
		.map(Event::into_format)
		.collect();

	Ok(get_message_events::v3::Response {
		start: from.to_string(),
		end: next_token.as_ref().map(ToString::to_string),
		chunk,
		state,
	})
}

pub(crate) async fn lazy_loading_witness<'a, I>(
	services: &Services,
	lazy_loading_context: &lazy_loading::Context<'_>,
	events: I,
) -> Witness
where
	I: Iterator<Item = &'a PdusIterItem> + Clone + Send,
{
	let oldest = events
		.clone()
		.map(|(count, _)| count)
		.copied()
		.min()
		.unwrap_or_else(PduCount::max);

	let newest = events
		.clone()
		.map(|(count, _)| count)
		.copied()
		.max()
		.unwrap_or_else(PduCount::max);

	let receipts = services.read_receipt.readreceipts_since(
		lazy_loading_context.room_id,
		oldest.into_unsigned(),
		Some(newest.into_unsigned()),
	);

	pin_mut!(receipts);
	let witness: Witness = events
		.stream()
		.map(ref_at!(1))
		.map(Event::sender)
		.map(ToOwned::to_owned)
		.chain(
			receipts
				.ready_take_while(|(_, c, _)| *c <= newest.into_unsigned())
				.map(|(user_id, ..)| user_id.to_owned()),
		)
		.collect()
		.await;

	services
		.lazy_loading
		.witness_retain(witness, lazy_loading_context)
		.await
}

async fn get_member_event(
	services: &Services,
	sender_user: &UserId,
	room_id: &RoomId,
	user_id: &UserId,
) -> Option<Raw<AnyStateEvent>> {
	services
		.state_accessor
		.room_state_get(room_id, &StateEventType::RoomMember, user_id.as_str())
		.map_ok(|event| event.without_private_unless_sender(Some(sender_user)))
		.map_ok(Event::into_format)
		.await
		.ok()
}

pub(crate) async fn event_filters(
	services: &Services,
	user_id: &UserId,
	item: PdusIterItem,
	bypass_visibility: bool,
) -> Option<PdusIterItem> {
	if bypass_visibility {
		return Some(item);
	}

	let item = ignored_filter(services, item, user_id).await?;
	let item = visibility_filter(services, item, user_id).await?;

	Some(item)
}

/// MSC3440 `related_by_*`: include an event only when another event relates
/// to it matching the filter's reverse-relation criteria. A no-op stage when
/// the filter carries neither field.
pub(crate) async fn related_by_filter(
	services: &Services,
	shortroomid: ShortRoomId,
	filter: &RoomEventFilter,
	item: PdusIterItem,
) -> Option<PdusIterItem> {
	if filter.related_by_senders.is_empty() && filter.related_by_rel_types.is_empty() {
		return Some(item);
	}

	let rel_types: RelTypes = filter
		.related_by_rel_types
		.iter()
		.map(String::as_str)
		.map(RelationType::from)
		.collect();

	let (count, _) = &item;
	let target = PduId { shortroomid, count: *count };

	services
		.pdu_metadata
		.has_incoming_relation(target, &filter.related_by_senders, &rel_types)
		.await
		.then_some(item)
}

#[inline]
pub(crate) async fn ignored_filter(
	services: &Services,
	item: PdusIterItem,
	user_id: &UserId,
) -> Option<PdusIterItem> {
	let (_, ref pdu) = item;

	is_ignored_pdu(services, pdu, user_id)
		.await
		.is_false()
		.then_some(item)
}

#[inline]
pub(crate) async fn is_ignored_pdu<Pdu>(
	services: &Services,
	event: &Pdu,
	user_id: &UserId,
) -> bool
where
	Pdu: Event,
{
	// exclude Synapse's dummy events from bloating up response bodies. clients
	// don't need to see this.
	if event.kind().to_cow_str() == "org.matrix.dummy_event" {
		return true;
	}

	if IGNORED_MESSAGE_TYPES
		.binary_search(event.kind())
		.is_err()
	{
		return false;
	}

	let ignored_server = services
		.config
		.is_forbidden_remote_server_name(event.sender().server_name());

	ignored_server
		|| services
			.users
			.user_is_ignored(event.sender(), user_id)
			.await
}

#[derive(Deserialize)]
pub(crate) struct TimelineQuery {
	#[serde(rename = "org.agentteams.history_before")]
	pub history_before: Option<OwnedEventId>,
	#[serde(rename = "org.agentteams.collapse_edits")]
	pub collapse_edits: Option<bool>,
}

pub(crate) fn timeline_query(uri: &Uri) -> Result<TimelineQuery> {
	serde_html_form::from_str(uri.query().unwrap_or_default())
		.map_err(|_| err!(Request(InvalidParam("Invalid history query"))))
}

#[derive(Deserialize)]
struct HistoryContent {
	msgtype: String,
	#[serde(default, rename = "org.agentteams.progress_only")]
	progress: bool,
	#[serde(default, rename = "org.agentteams.streaming")]
	streaming: bool,
	#[serde(rename = "m.relates_to")]
	relation: Option<HistoryRelation>,
}

#[derive(Deserialize)]
struct HistoryRelation {
	event_id: Option<OwnedEventId>,
	rel_type: Option<RelationType>,
}

#[derive(Deserialize)]
struct EditContent {
	#[serde(rename = "m.new_content")]
	content: Option<EditBody>,
}

#[derive(Deserialize)]
struct EditBody {
	body: Option<String>,
}

impl EditContent {
	fn has_body(&self) -> bool {
		self.content
			.as_ref()
			.and_then(|c| c.body.as_deref())
			.is_some_and(|b| !b.trim().is_empty())
	}
}

struct Snapshot {
	sender: OwnedUserId,
	count: PduCount,
}

impl Snapshot {
	fn supersedes(&self, sender: &UserId, count: PduCount) -> bool {
		self.sender == sender && self.count > count
	}
}

/// Look up the newest replacement once per target, including across page
/// boundaries. Missing or unusable snapshots must never hide an earlier body.
pub(crate) struct EditFilter<'a> {
	services: &'a Services,
	user: &'a UserId,
	before: Option<PduCount>,
	latest: HashMap<OwnedEventId, Option<Snapshot>>,
}

impl<'a> EditFilter<'a> {
	pub(crate) fn new(
		services: &'a Services,
		user: &'a UserId,
		enabled: bool,
		before: Option<PduCount>,
	) -> Self {
		Self {
			services,
			user,
			before: enabled.then(|| {
				before.unwrap_or_else(|| {
					PduCount::Normal(services.globals.current_count()).saturating_add(1)
				})
			}),
			latest: HashMap::new(),
		}
	}

	async fn snapshot(&self, target: &EventId, room: &RoomId) -> Option<Snapshot> {
		let parent = self
			.services
			.timeline
			.get_pdu(target)
			.await
			.ok()?;
		if parent.room_id() != room || *parent.kind() != RoomMessage {
			return None;
		}
		let edit = self
			.services
			.pdu_metadata
			.newest_replacement(&parent, self.before)
			.await?;
		let access = &self.services.state_accessor;
		if !edit.get_content::<EditContent>().ok()?.has_body()
			|| access.erased_for(self.user, &edit).await
			|| !access.user_can_see_event(self.user, &edit).await
		{
			return None;
		}
		let id = self
			.services
			.timeline
			.get_pdu_id(edit.event_id())
			.await
			.ok()?;
		Some(Snapshot {
			sender: edit.sender().to_owned(),
			count: id.pdu_count(),
		})
	}

	pub(crate) async fn keep(&mut self, count: PduCount, pdu: &PduEvent) -> bool {
		if self.before.is_none() || *pdu.kind() != RoomMessage {
			return true;
		}
		let Some(HistoryRelation {
			rel_type: Some(RelationType::Replacement),
			event_id: Some(target),
		}) = pdu.get_content::<HistoryContent>()
			.ok()
			.and_then(|c| c.relation)
		else {
			return true;
		};
		let latest = if let Some(cached) = self.latest.get(&target) {
			cached
		} else {
			let snapshot = self.snapshot(&target, pdu.room_id()).await;
			self.latest.entry(target).or_insert(snapshot)
		};
		latest
			.as_ref()
			.is_none_or(|newest| !newest.supersedes(pdu.sender(), count))
	}

	pub(crate) fn apply<S>(self, events: S) -> impl Stream<Item = PdusIterItem> + Send + 'a
	where
		S: Stream<Item = PdusIterItem> + Send + 'a,
	{
		stream::unfold((self, Box::pin(events)), async |(mut edits, mut events)| {
			while let Some((count, pdu)) = events.next().await {
				if edits.keep(count, &pdu).await {
					return Some(((count, pdu), (edits, events)));
				}
			}
			None
		})
	}
}

#[inline]
pub(crate) fn event_filter(
	item: PdusIterItem,
	filter: &RoomEventFilter,
	history: bool,
) -> Option<PdusIterItem> {
	let (_, pdu) = &item;
	if !filter.matches(pdu) {
		return None;
	}
	if history {
		if *pdu.kind() != RoomMessage || pdu.is_redacted() {
			return None;
		}
		let content = pdu.get_content::<HistoryContent>().ok()?;
		if content.msgtype != "m.text"
			|| content.progress
			|| content.streaming
			|| content.relation.and_then(|r| r.rel_type) == Some(RelationType::Replacement)
		{
			return None;
		}
	}
	Some(item)
}

/// MSC4115: stamp `unsigned.membership` on a served PDU with the requesting
/// user's membership at the time of the event. The MSC permits omitting the
/// property when calculating it is expensive, so the project restricts it to
/// encrypted rooms where membership-vs-event ordering matters for key share.
#[inline]
pub(crate) async fn annotate_membership(
	services: &Services,
	pdu: &mut PduEvent,
	user_id: &UserId,
	encrypted: bool,
) {
	if !encrypted {
		return;
	}

	let membership = services
		.state_accessor
		.user_membership_at_pdu(user_id, pdu)
		.await;

	pdu.add_membership(&membership).log_err().ok();
}

/// `annotate_membership` consume-and-return adapter for stream chains.
#[inline]
pub async fn with_membership(
	services: &Services,
	mut pdu: PduEvent,
	user_id: &UserId,
	encrypted: bool,
) -> PduEvent {
	annotate_membership(services, &mut pdu, user_id, encrypted).await;
	pdu
}

/// `with_membership` adapter for timeline-iterator items.
#[inline]
pub(crate) async fn add_membership_unsigned(
	services: &Services,
	(count, pdu): PdusIterItem,
	user_id: &UserId,
	encrypted: bool,
) -> PdusIterItem {
	(count, with_membership(services, pdu, user_id, encrypted).await)
}

#[cfg_attr(debug_assertions, tuwunel_core::ctor(unsafe))]
fn _is_sorted() {
	debug_assert!(
		IGNORED_MESSAGE_TYPES.is_sorted(),
		"IGNORED_MESSAGE_TYPES must be sorted by the developer"
	);
}

#[cfg(test)]
mod history_tests {
	use serde_json::json;

	use super::*;

	#[test]
	fn collapse_is_default_but_recovery_stays_opt_in() {
		let query = timeline_query(&"/messages?limit=20".parse().unwrap()).unwrap();
		assert!(query.history_before.is_none() && query.collapse_edits.unwrap_or(true));
		let uri = "/messages?org.agentteams.collapse_edits=false"
			.parse()
			.unwrap();
		assert_eq!(timeline_query(&uri).unwrap().collapse_edits, Some(false));
		let uri = "/messages?org.agentteams.history_before=%24anchor"
			.parse()
			.unwrap();
		assert_eq!(
			timeline_query(&uri)
				.unwrap()
				.history_before
				.unwrap()
				.as_str(),
			"$anchor"
		);
	}

	#[test]
	fn only_recovery_excludes_progress_and_standalone_edits() {
		let filter = RoomEventFilter::default();
		for (content, keep) in [
			(json!({"msgtype":"m.text","body":"final"}), true),
			(
				json!({"msgtype":"m.text","body":"reply","m.relates_to":{"m.in_reply_to":{"event_id":"$a"}}}),
				true,
			),
			(json!({"msgtype":"m.notice","body":"processing"}), false),
			(json!({"msgtype":"m.text","org.agentteams.progress_only":true}), false),
			(json!({"msgtype":"m.text","org.agentteams.streaming":true}), false),
			(
				json!({"msgtype":"m.text","m.relates_to":{"rel_type":"m.replace","event_id":"$a"}}),
				false,
			),
		] {
			let pdu: PduEvent = serde_json::from_value(json!({
				"type": "m.room.message", "content": content, "event_id":"$test",
				"room_id":"!room:example.com", "sender":"@alice:example.com",
				"prev_events":[], "auth_events":[], "origin_server_ts":1, "depth":1,
				"hashes":{"sha256":"test"}
			}))
			.unwrap();
			let item = (PduCount::min(), pdu);
			assert!(event_filter(item.clone(), &filter, false).is_some());
			assert_eq!(event_filter(item, &filter, true).is_some(), keep);
		}
	}

	#[test]
	fn latest_and_concurrent_edits_survive() {
		let sender = ruma::user_id!("@agent:example.com");
		let latest = Snapshot {
			sender: sender.to_owned(),
			count: PduCount::Normal(400),
		};
		assert!(latest.supersedes(sender, PduCount::Normal(399)));
		assert!(!latest.supersedes(sender, PduCount::Normal(400)));
		assert!(!latest.supersedes(sender, PduCount::Normal(401)));
		assert!(!latest.supersedes(ruma::user_id!("@other:example.com"), PduCount::Normal(399)));
	}

	#[test]
	fn missing_or_blank_body_cannot_supersede_an_edit() {
		for content in [json!({}), json!({"m.new_content":{"org.agentteams.queued":true}})] {
			assert!(
				!serde_json::from_value::<EditContent>(content)
					.unwrap()
					.has_body()
			);
		}
		for (body, usable) in [
			(json!("still streaming"), true),
			(json!(""), false),
			(json!("   "), false),
			(json!(null), false),
		] {
			let content = json!({
				"msgtype":"m.text","body":"* ",
				"m.new_content":{"msgtype":"m.text","body":body,"org.agentteams.streaming":true},
				"m.relates_to":{"rel_type":"m.replace","event_id":"$root"}
			});
			let edit: EditContent = serde_json::from_value(content).unwrap();
			assert_eq!(edit.has_body(), usable);
		}
	}
}
