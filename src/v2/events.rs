// SPDX-FileCopyrightText: 2025 Famedly GmbH (info@famedly.com)
//
// SPDX-License-Identifier: Apache-2.0

// Some fields are optional in the spec, but they should not be
#![allow(missing_docs)]
use std::{collections::BTreeSet, time::Instant};

use anyhow::{Context as _, Result};
use anyhow_trace::anyhow_trace;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::Zitadel;

#[anyhow_trace]
impl Zitadel {
	/// [Search Events](https://zitadel.com/docs/apis/resources/admin/admin-service-list-events)
	pub async fn list_events(&self, req: &V1ListEventsRequest) -> Result<Vec<V1Event>> {
		let request =
			self.client.post(self.make_url("admin/v1/events/_search")?).json(req).build()?;

		Ok(self.send_request::<V1ListEventsResponse>(request).await?.events.unwrap_or_default())
	}

	/// Every event of these types dated after `after`, oldest first, and the
	/// dates with more events than Zitadel shows.
	pub async fn events_after(
		&self,
		after: Micros,
		types: &[&str],
	) -> Result<(Vec<V1Event>, Vec<Micros>)> {
		let mut events = Vec::new();
		let mut too_many = Vec::new();
		for types in types.chunks(MAX_EVENT_TYPES) {
			let (read, crowded) = every_event(after, |since, until| async move {
				self.list_events(&V1ListEventsRequest {
					asc: Some(true),
					limit: Some(PAGE_SIZE.try_into()?),
					event_types: Some(types.iter().map(|&kind| kind.to_owned()).collect()),
					range: Some(CreationDateRange {
						since: Some(date(since)?),
						until: until.map(date).transpose()?,
					}),
					..V1ListEventsRequest::default()
				})
				.await
			})
			.await?;
			events.extend(read);
			too_many.extend(crowded);
		}
		events.sort_by_key(V1Event::micros);
		too_many.sort_unstable();
		too_many.dedup();
		Ok((events, too_many))
	}
}

/// The most Zitadel answers at once.
pub const PAGE_SIZE: usize = 1000;

/// The most event types Zitadel searches for at once.
const MAX_EVENT_TYPES: usize = 30;

/// Microseconds since 1970, the precision Zitadel stores.
pub type Micros = i64;

/// When an event happened, its aggregate and its number there.
pub type EventKey = (Micros, String, String);

/// Zitadel dates an event by the begin of its transaction, so that one can show
/// up after a newer one. `Eventstore.PushTimeout` (15 seconds unless
/// configured) ends every transaction: what is older than this has shown up.
pub const OPEN_TRANSACTIONS: Micros = 60 * 1_000_000;

fn date(micros: Micros) -> Result<OffsetDateTime> {
	OffsetDateTime::from_unix_timestamp_nanos(i128::from(micros) * 1000)
		.context("The date of an event is no date")
}

/// Reads by ranges of dates and halves a range until it fits a page. Reading on
/// from the last event of a page would miss one that Zitadel shows after
/// younger ones.
// Not `AsyncFn`: its future cannot be proven `Send`.
async fn every_event<Page, Fut>(after: Micros, page: Page) -> Result<(Vec<V1Event>, Vec<Micros>)>
where
	Page: Fn(Micros, Option<Micros>) -> Fut,
	Fut: Future<Output = Result<Vec<V1Event>>> + Send,
{
	let mut events = Vec::new();
	let mut too_many = Vec::new();
	// Both ends are exclusive.
	let mut ranges = vec![(after, None)];
	while let Some((since, until)) = ranges.pop() {
		let read = page(since, until).await?;
		if read.len() < PAGE_SIZE {
			events.extend(read);
			continue;
		}
		let middle = match until {
			Some(until) if until - since == 2 => {
				events.extend(read);
				too_many.push(since + 1);
				continue;
			}
			Some(until) => since.midpoint(until),
			None => read.iter().map(V1Event::micros).fold(since + 1, Micros::max),
		};
		ranges.push((middle, until));
		ranges.push((since, Some(middle + 1)));
	}
	Ok((events, too_many))
}

impl V1Event {
	/// The date of the event.
	#[must_use]
	pub fn micros(&self) -> Micros {
		self.creation_date.unix_timestamp() * 1_000_000
			+ Micros::from(self.creation_date.microsecond())
	}

	/// Aggregate ID is "" when Zitadel names no aggregate.
	#[must_use]
	pub fn key(&self) -> EventKey {
		let id = self.aggregate.as_ref().map(|aggregate| aggregate.id.clone());
		(self.micros(), id.unwrap_or_default(), self.sequence.clone())
	}
}

/// What one reading found.
#[derive(Clone, Debug)]
pub struct EventsRead {
	/// The events that were not known yet, oldest first.
	pub new: Vec<V1Event>,
	/// Dates with more events than Zitadel shows.
	pub too_many: Vec<Micros>,
	/// The newest date read, less the time the reading took: what showed up
	/// behind the reading is older than the newest by as much. `None` when
	/// nothing was read.
	pub newest: Option<Micros>,
}

/// How far a follower of the event log has come.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventCursor {
	/// Every event up to here is done.
	pub position: Micros,
	/// Those after it of which that is true too.
	pub done: BTreeSet<EventKey>,
}

impl EventCursor {
	/// Whether the event is done.
	#[must_use]
	pub fn is_known(&self, key: &EventKey) -> bool {
		key.0 <= self.position || self.done.contains(key)
	}

	/// Reads every event of these types after the position.
	pub async fn read(&self, zitadel: &Zitadel, types: &[&str]) -> Result<EventsRead> {
		let began = Instant::now();
		let (events, too_many) = zitadel.events_after(self.position, types).await?;
		let took = Micros::try_from(began.elapsed().as_micros()).unwrap_or(Micros::MAX);
		let newest =
			events.iter().map(V1Event::micros).max().map(|newest| newest.saturating_sub(took));
		let new = events.into_iter().filter(|event| !self.is_known(&event.key())).collect();
		Ok(EventsRead { new, too_many, newest })
	}

	/// Marks one event done.
	pub fn done(&mut self, key: EventKey) {
		self.done.insert(key);
	}

	/// Call once every new event up to `newest` (of `EventsRead::newest`) is
	/// done or kept elsewhere: moves the position to `OPEN_TRANSACTIONS` before
	/// it (never back) and forgets the done events at or before it.
	pub fn advance(&mut self, newest: Micros) {
		self.position = self.position.max(newest.saturating_sub(OPEN_TRANSACTIONS));
		self.done.retain(|(date, ..)| *date > self.position);
	}
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V1ListEventsResponse {
	pub events: Option<Vec<V1Event>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V1ListEventsRequest {
	// type: string
	// format: uint64
	// example: '2'
	/// Sequence represents the order of events. It's always counting. If asc is
	/// false, the sequence is used as lesser than filter. If asc is true
	/// sequence is used as greater than filter. If the sequence is 0 the field
	/// is ignored.
	pub sequence: Option<String>,

	// type: integer
	// format: int64
	// example: 20
	/// Maximum amount of events returned.
	pub limit: Option<i64>,

	/// default is descending sorting order
	pub asc: Option<bool>,

	// type: string
	// example: '69629023906488334'
	pub editor_user_id: Option<String>,

	// type: array
	// example:
	//   - user.human.added
	//   - user.machine
	// items:
	//   type: string
	/// The types are filtered by 'or' and must match the type exactly.
	pub event_types: Option<Vec<String>>,

	// type: string
	// example: '69629023906488334'
	pub aggregate_id: Option<String>,

	// type: array
	// example: user
	// items:
	//   type: string
	pub aggregate_types: Option<Vec<String>>,

	// type: string
	// example: '69629023906488334'
	pub resource_owner: Option<String>,

	// type: string
	// format: date-time
	// example: '2019-04-01T08:45:00.000000Z'
	/// Use `from` instead.
	pub creation_date: Option<OffsetDateTime>,

	// $ref: '#/definitions/ListEventsRequestcreation_date_range'
	pub range: Option<CreationDateRange>,

	// type: string
	// format: date-time
	// example: '2019-04-01T08:45:00.000000Z'
	/// If asc is false, the events returned are older than the UTC from date.
	/// If asc is true, the events returned are younger than from.
	#[serde(with = "time::serde::rfc3339::option")]
	pub from: Option<OffsetDateTime>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CreationDateRange {
	// type: string
	// format: date-time
	// example: '2019-04-01T08:45:00.000000Z'
	/// The events returned are younger than the UTC since date
	#[serde(with = "time::serde::rfc3339::option")]
	pub since: Option<OffsetDateTime>,

	// type: string
	// format: date-time
	// example: '2019-04-01T08:45:00.000000Z'
	/// The events returned are older than the UTC until date.
	#[serde(with = "time::serde::rfc3339::option")]
	pub until: Option<OffsetDateTime>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V1Event {
	// $ref: '#/definitions/v1Editor'
	pub editor: Option<V1Editor>,

	// $ref: '#/definitions/v1Aggregate'
	pub aggregate: Option<V1Aggregate>,

	// type: string
	// format: uint64
	// optional in the spec
	pub sequence: String,

	// type: string
	// format: date-time
	// example: '2019-04-01T08:45:00.000000Z'
	// optional in the spec
	/// The timestamp the event occurred
	#[serde(with = "time::serde::rfc3339")]
	pub creation_date: OffsetDateTime,

	// type: object
	// example:
	//   firstName: Gigi
	//   lastName: Giraffe
	//   userName: gigi@zitadel.com
	//   displayName: Gigi
	/// Payload contains the data of the event.
	pub payload: Option<serde_json::Value>,

	// $ref: '#/definitions/v1EventType'
	// optional in the spec
	pub r#type: V1EventType,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V1Editor {
	// type: string
	// example: '165617389845094785'
	// optional in the spec
	// Zitadel leaves all three out for an event it made itself or one of a
	// removed user.
	#[serde(default)]
	pub user_id: String,

	// type: string
	// example: Minnie Mouse
	// optional in the spec
	#[serde(default)]
	pub display_name: String,

	// type: string
	// example: Management-API
	// optional in the spec
	#[serde(default)]
	pub service: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V1Aggregate {
	// type: string
	// example: '165617850743094785'
	// optional in the spec
	pub id: String,

	// $ref: '#/definitions/v1AggregateType'
	pub r#type: Option<V1AggregateType>,

	// type: string
	// example: '165617850930497249'
	// optional in the spec
	pub resource_owner: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct V1EventType {
	// type: string
	// example: user.human.added
	// optional in the spec
	pub r#type: String,

	// $ref: '#/definitions/v1LocalizedMessage'
	pub localized: Option<super::management::V1LocalizedMessage>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct V1AggregateType {
	// type: string
	// example: user
	pub r#type: Option<String>,

	// $ref: '#/definitions/v1LocalizedMessage'
	pub localized: Option<super::management::V1LocalizedMessage>,
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
	use std::collections::BTreeSet;

	use super::*;

	fn event(id: usize, micros: Micros) -> V1Event {
		V1Event {
			editor: None,
			aggregate: Some(V1Aggregate { id: id.to_string(), ..V1Aggregate::default() }),
			sequence: "1".to_owned(),
			creation_date: OffsetDateTime::UNIX_EPOCH + time::Duration::microseconds(micros),
			payload: None,
			r#type: V1EventType { r#type: "user.locked".to_owned(), localized: None },
		}
	}

	/// Zitadel with events of these dates, in the order it shows them in. Both
	/// ends of a range are exclusive.
	async fn read(dates: &[Micros]) -> (usize, Vec<Micros>) {
		let stored: Vec<_> = dates.iter().enumerate().map(|(id, date)| event(id, *date)).collect();
		let stored = &stored;
		let (events, too_many) = every_event(0, |since, until| async move {
			Ok(stored
				.iter()
				.filter(|event| {
					event.micros() > since && until.is_none_or(|until| event.micros() < until)
				})
				.take(PAGE_SIZE)
				.cloned()
				.collect())
		})
		.await
		.expect("no error");
		let ids: BTreeSet<_> = events.into_iter().map(|event| event.key().1).collect();
		(ids.len(), too_many)
	}

	#[tokio::test]
	async fn event_shown_after_younger_ones_is_read() {
		let mut dates: Vec<Micros> = (1..=1000).map(|i| 1_000_000 + i).collect();
		dates.push(950_000);
		dates.extend((1..=1500).map(|i| 2_000_000 + i));
		assert_eq!(read(&dates).await, (dates.len(), vec![]));
	}

	#[tokio::test]
	async fn one_date_with_more_events_than_a_page_is_named() {
		let mut dates = vec![7; 1200];
		dates.extend([6, 8, 9]);
		assert_eq!(read(&dates).await, (PAGE_SIZE + 3, vec![7]));
		let dates = vec![7; 999];
		assert_eq!(read(&dates).await, (999, vec![]));
	}

	/// Zitadel refuses a search for more than 30 event types.
	#[tokio::test]
	async fn more_types_than_one_search_takes_are_all_read() {
		use reqwest_middleware::ClientBuilder;
		use serde_json::{Value, json};
		use wiremock::{
			Mock, MockServer, Request, ResponseTemplate,
			matchers::{method, path},
		};

		use crate::v2::private_key_jwt::{KeyType, PrivateKeyJWTFile};

		let server = MockServer::start().await;
		let token = json!({ "access_token": "t", "token_type": "Bearer", "expires_in": 600 });
		Mock::given(method("POST"))
			.and(path("/oauth/v2/token"))
			.respond_with(ResponseTemplate::new(200).set_body_json(token))
			.mount(&server)
			.await;
		Mock::given(method("POST"))
			.and(path("/admin/v1/events/_search"))
			.respond_with(|request: &Request| {
				let query: Value = request.body_json().expect("JSON");
				let types = query["eventTypes"].as_array().expect("types").clone();
				if types.len() > 30 {
					let message = "invalid ListEventsRequest.EventTypes: value must contain no more \
					               than 30 item(s)";
					return ResponseTemplate::new(400)
						.set_body_json(json!({ "code": 3, "message": message }));
				}
				let events: Vec<_> = types
					.iter()
					.map(|kind| {
						json!({
							"aggregate": { "id": kind, "resourceOwner": "org" },
							"sequence": "1",
							"creationDate": "2026-01-01T00:00:00.000001Z",
							"type": { "type": kind },
						})
					})
					.collect();
				ResponseTemplate::new(200).set_body_json(json!({ "events": events }))
			})
			.mount(&server)
			.await;
		let dir = tempfile::tempdir().expect("a directory");
		let key_file = dir.path().join("key.json");
		let key = PrivateKeyJWTFile {
			r#type: KeyType::ServiceAccount,
			key_id: String::new(),
			key: include_str!("../../tests/fixtures/test-rsa.key").to_owned(),
			id: String::new(),
		};
		std::fs::write(&key_file, serde_json::to_string(&key).expect("JSON")).expect("written");
		let url = url::Url::parse(&server.uri()).expect("a URL");
		let client = ClientBuilder::new(reqwest::Client::new()).build();
		let zitadel = Zitadel::new(client, url, key_file, None).await.expect("a client");
		let types: Vec<String> = (0..31).map(|i| format!("type.{i}")).collect();
		let types: Vec<&str> = types.iter().map(String::as_str).collect();

		let (events, too_many) = zitadel.events_after(0, &types).await.expect("read");

		assert_eq!(events.len(), 31, "an event of each type");
		assert!(too_many.is_empty());
	}

	/// Only type-checked: a consumer calls these from `#[async_trait]` methods
	/// and spawned tasks, which need `Send` futures.
	#[allow(dead_code)]
	fn reading_futures_are_send(zitadel: &Zitadel, cursor: &EventCursor) {
		fn assert_send<T: Send>(_: T) {}
		assert_send(zitadel.events_after(0, &[]));
		assert_send(cursor.read(zitadel, &[]));
	}

	#[test]
	fn event_with_an_empty_or_missing_editor_parses() {
		let json = |editor: &str| {
			format!(
				r#"{{{editor} "sequence": "3", "creationDate": "2026-01-01T00:00:00.000001Z",
				"type": {{"type": "user.locked"}}}}"#
			)
		};
		for editor in [r#""editor": {},"#, ""] {
			let event: V1Event = serde_json::from_str(&json(editor)).expect("parses");
			assert_eq!(event.key().2, "3");
		}
		let event: V1Event = serde_json::from_str(&json(r#""editor": {},"#)).expect("parses");
		assert_eq!(event.editor.expect("editor").user_id, "");
	}

	#[test]
	fn event_at_or_before_the_position_or_done_is_known() {
		let mut cursor = EventCursor { position: 100, ..EventCursor::default() };
		let key = |date| (date, "a".to_owned(), "1".to_owned());
		assert!(cursor.is_known(&key(99)));
		assert!(cursor.is_known(&key(100)));
		assert!(!cursor.is_known(&key(101)));
		cursor.done(key(101));
		assert!(cursor.is_known(&key(101)));
	}

	#[test]
	fn advance_moves_the_position_behind_the_newest_event_and_never_back() {
		let key = |date| (date, "a".to_owned(), "1".to_owned());
		let mut cursor = EventCursor::default();
		cursor.done(key(OPEN_TRANSACTIONS));
		cursor.done(key(OPEN_TRANSACTIONS + 1));
		cursor.advance(2 * OPEN_TRANSACTIONS);
		assert_eq!(cursor.position, OPEN_TRANSACTIONS);
		assert_eq!(cursor.done, BTreeSet::from([key(OPEN_TRANSACTIONS + 1)]));

		cursor.advance(1);
		assert_eq!(cursor.position, OPEN_TRANSACTIONS);
		assert_eq!(cursor.done.len(), 1);
	}

	#[test]
	fn cursor_has_the_form_sum_saves() {
		let json = r#"{"position":5,"done":[[7,"agg","2"]]}"#;
		let cursor: EventCursor = serde_json::from_str(json).expect("parses");
		assert_eq!(cursor.position, 5);
		assert!(cursor.is_known(&(7, "agg".to_owned(), "2".to_owned())));
		assert_eq!(serde_json::to_string(&cursor).expect("serializes"), json);
	}
}
