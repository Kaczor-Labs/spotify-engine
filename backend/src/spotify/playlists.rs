// Adapted from spotatui, MIT. See THIRD_PARTY_NOTICES.md. Maintained in this repository.
//! Playlists from playlist/v2: the user's list, contents and edits.

use super::api::{PageUrl, Paging, Query, api_error};
use super::json::{self, Uri};
use super::metadata;
use super::session::SpotifySession;
use chrono::{DateTime, Utc};
use librespot_core::SpotifyId;
use librespot_protocol::playlist4_external::{
    Add, ChangeInfo, Delta, Item, ItemAttributes, ListAttributes, ListAttributesPartialState,
    ListChanges, MetaItem, Op, Rem, SelectedListContent, UpdateListAttributes, op::Kind,
};
use protobuf::MessageField;
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const ROOTLIST_TTL: Duration = Duration::from_secs(30);
/// Longer than any list, so one read returns all of it.
const WHOLE_LIST: usize = 100_000;
/// The base revision of a playlist that does not exist yet.
const NEW_PLAYLIST_REVISION: &[u8] = b"\0\0\0\0root";

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// The user's playlist list as last read in this session.
#[derive(Default)]
pub struct RootlistCache(Mutex<Option<(SelectedListContent, Instant)>>);

async fn rootlist(session: &SpotifySession, fresh: bool) -> anyhow::Result<SelectedListContent> {
    let mut cache = session.caches().rootlist.0.lock().await;
    if let Some((content, fetched)) = cache.as_ref() {
        if !fresh && fetched.elapsed() < ROOTLIST_TTL {
            return Ok(content.clone());
        }
    }
    let content = session.api().rootlist(WHOLE_LIST).await?;
    *cache = Some((content.clone(), Instant::now()));
    Ok(content)
}

async fn forget_rootlist(session: &SpotifySession) {
    *session.caches().rootlist.0.lock().await = None;
}

/// The playlists of the user's list, in sidebar order: their ids and what
/// the list says of each. Folder markers and playlists the list reports as
/// failed (status 400 or more) are left out, so every reader sees the same set.
fn listed_playlists(content: &SelectedListContent) -> Vec<(&str, Option<&MetaItem>)> {
    let contents = &content.contents;
    contents
        .items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let Some(Uri {
                kind: "playlist",
                id,
            }) = Uri::parse(item.uri())
            else {
                return None;
            };
            let meta = contents.meta_items.get(index);
            if meta.is_some_and(|meta| meta.status_code() >= 400) {
                return None;
            }
            Some((id, meta))
        })
        .collect()
}

/// Playlist uris in the user's list, in sidebar order, as `me/playlists`
/// lists them.
pub async fn listed_uris(session: &SpotifySession) -> anyhow::Result<Vec<String>> {
    let content = rootlist(session, false).await?;
    Ok(listed_playlists(&content)
        .into_iter()
        .map(|(id, _)| json::uri("playlist", id))
        .collect())
}

fn playlist_images(attributes: &ListAttributes) -> Value {
    if !attributes.picture_size.is_empty() {
        let size = |name: &str| json::cover_size(name).unwrap_or(64);
        let mut sizes: Vec<_> = attributes.picture_size.iter().collect();
        sizes.sort_by_key(|picture| std::cmp::Reverse(size(picture.target_name())));
        return Value::Array(
      sizes
        .into_iter()
        .map(|picture| json!({ "url": picture.url(), "width": size(picture.target_name()), "height": size(picture.target_name()) }))
        .collect(),
    );
    }
    if attributes.has_picture() && !attributes.picture().is_empty() {
        return json!([{ "url": json::image_url(attributes.picture()) }]);
    }
    json!([])
}

fn simplified_playlist(
    id: &str,
    attributes: &ListAttributes,
    length: i32,
    owner: &str,
    revision: &[u8],
) -> Value {
    json::playlist(
        id,
        json::PlaylistInfo {
            name: attributes.name(),
            description: attributes.description(),
            collaborative: attributes.collaborative(),
            images: playlist_images(attributes),
            owner: json::user(owner, owner),
            snapshot_id: hex::encode(revision),
            total: length.max(0).into(),
        },
    )
}

/// `GET me/playlists`.
pub async fn user_playlists(
    session: &SpotifySession,
    paging: Paging,
    url: &PageUrl,
) -> anyhow::Result<Value> {
    let content = rootlist(session, false).await?;
    let playlists: Vec<Value> = listed_playlists(&content)
        .into_iter()
        .map(|(id, meta)| match meta {
            Some(meta) => simplified_playlist(
                id,
                &meta.attributes,
                meta.length(),
                meta.owner_username(),
                meta.revision(),
            ),
            None => simplified_playlist(id, &ListAttributes::new(), 0, "", &[]),
        })
        .collect();
    Ok(json::page(
        paging.window(&playlists).to_vec(),
        paging.offset,
        paging.limit,
        playlists.len(),
        url,
    ))
}

async fn fetch_playlist(
    session: &SpotifySession,
    id: &str,
    from: usize,
    length: usize,
) -> anyhow::Result<SelectedListContent> {
    session
        .api()
        .playlist(&playlist_id(id)?, from, length)
        .await
        .map_err(Into::into)
}

/// `GET playlists/{id}`.
pub async fn playlist(session: &SpotifySession, id: &str) -> anyhow::Result<Value> {
    let content = fetch_playlist(session, id, 0, 1).await?;
    Ok(simplified_playlist(
        id,
        &content.attributes,
        content.length(),
        content.owner_username(),
        content.revision(),
    ))
}

fn local_track(uri: &str) -> Value {
    // A part is form-encoded, and a literal `&` would end it early.
    let decode = |part: &str| {
        url::form_urlencoded::parse(format!("x={}", part.replace('&', "%26")).as_bytes())
            .next()
            .map(|(_, value)| value.into_owned())
            .unwrap_or_default()
    };
    let parts: Vec<&str> = uri.splitn(6, ':').collect();
    let part = |index: usize| {
        parts
            .get(index)
            .map(|part| decode(part))
            .unwrap_or_default()
    };
    // A length that is negative, unreadable or too large to count in
    // milliseconds is unknown, which the Web API writes as 0.
    let duration_ms = part(5)
        .parse::<i64>()
        .ok()
        .and_then(|seconds| seconds.checked_mul(1000))
        .filter(|duration_ms| *duration_ms >= 0)
        .unwrap_or(0);
    json!({
      "id": null,
      "uri": uri,
      "type": "track",
      "name": part(4),
      "artists": [{ "name": part(2), "external_urls": {} }],
      "album": { "name": part(3), "artists": [], "images": [], "external_urls": {} },
      "duration_ms": duration_ms,
      "disc_number": 0,
      "track_number": 0,
      "explicit": false,
      "is_local": true,
      "external_ids": {},
      "external_urls": {},
      "popularity": 0,
    })
}

/// `GET playlists/{id}/items`. With a `fields` filter the items carry only
/// `item`, as the filtered Web API answer does.
pub async fn playlist_items(
    session: &SpotifySession,
    id: &str,
    query: Query<'_>,
    url: &PageUrl,
) -> anyhow::Result<Value> {
    let paging = query.paging(100);
    let filtered = query.get("fields").is_some();
    let content = fetch_playlist(session, id, paging.offset, paging.limit).await?;
    let items = &content.contents.items;
    let uris: Vec<String> = items.iter().map(|item| item.uri().to_string()).collect();
    let objects = metadata::playables(session, &uris).await?;

    let entries = items
        .iter()
        .map(|item| {
            let uri = item.uri();
            let is_local = uri.starts_with("spotify:local:");
            let object = if is_local {
                local_track(uri)
            } else {
                objects.get(uri).cloned().unwrap_or(Value::Null)
            };
            if filtered {
                return json!({ "item": object, "is_local": is_local });
            }
            let mut entry = json!({ "item": object, "is_local": is_local });
            let attributes = &item.attributes;
            if attributes.timestamp() > 0 {
                entry["added_at"] = json!(
                    DateTime::<Utc>::from_timestamp_millis(attributes.timestamp())
                        .unwrap_or_default()
                        .to_rfc3339()
                );
            }
            if !attributes.added_by().is_empty() {
                entry["added_by"] = json::user(attributes.added_by(), attributes.added_by());
            }
            entry
        })
        .collect();
    let mut page = json::page(
        entries,
        paging.offset,
        paging.limit,
        content.length().max(0) as usize,
        url,
    );
    page["snapshot_id"] = json!(hex::encode(content.revision()));
    Ok(page)
}

fn list_changes(session: &SpotifySession, base_revision: &[u8], ops: Vec<Op>) -> ListChanges {
    let mut info = ChangeInfo::new();
    info.set_user(session.username());
    info.set_timestamp(now_ms());
    let mut changes = ListChanges::new();
    changes.set_base_revision(base_revision.to_vec());
    changes.deltas.push(Delta {
        ops,
        info: MessageField::some(info),
        ..Default::default()
    });
    changes.set_want_resulting_revisions(true);
    changes.set_want_sync_result(true);
    changes
}

fn item(uri: &str, timestamp: bool, public: Option<bool>) -> Item {
    let mut item = Item::new();
    item.set_uri(uri.to_string());
    let mut attributes = ItemAttributes::new();
    if timestamp {
        attributes.set_timestamp(now_ms());
    }
    if let Some(public) = public {
        attributes.set_public(public);
    }
    item.attributes = MessageField::some(attributes);
    item
}

fn add_op(items: Vec<Item>, from_index: Option<i32>) -> Op {
    let mut add = Add::new();
    add.items = items;
    match from_index {
        Some(index) => add.set_from_index(index),
        None => add.set_add_last(true),
    }
    let mut op = Op::new();
    op.set_kind(Kind::ADD);
    op.add = MessageField::some(add);
    op
}

fn remove_op(index: i32, uri: &str) -> Op {
    let mut rem = Rem::new();
    rem.set_from_index(index);
    rem.set_length(1);
    rem.items.push(item(uri, false, None));
    let mut op = Op::new();
    op.set_kind(Kind::REM);
    op.rem = MessageField::some(rem);
    op
}

fn rename_op(name: &str, description: Option<&str>) -> Op {
    let mut values = ListAttributes::new();
    values.set_name(name.to_string());
    if let Some(description) = description {
        values.set_description(description.to_string());
    }
    let mut op = Op::new();
    op.set_kind(Kind::UPDATE_LIST_ATTRIBUTES);
    op.update_list_attributes = MessageField::some(UpdateListAttributes {
        new_attributes: MessageField::some(ListAttributesPartialState {
            values: MessageField::some(values),
            ..Default::default()
        }),
        ..Default::default()
    });
    op
}

fn playlist_id(id: &str) -> anyhow::Result<SpotifyId> {
    SpotifyId::from_base62(id)
        .map_err(|_| api_error(StatusCode::BAD_REQUEST, "Invalid playlist id"))
}

/// Sends an edit and returns the playlist's new revision. The user's list
/// holds each playlist's name, length and revision, so it is read again
/// next time, even after a failed or timed-out edit that may have landed.
async fn edit(
    session: &SpotifySession,
    id: &str,
    changes: &ListChanges,
) -> anyhow::Result<Vec<u8>> {
    let id = playlist_id(id)?;
    let reply = session.api().post_playlist_changes(&id, changes).await;
    forget_rootlist(session).await;
    Ok(reply?.revision().to_vec())
}

async fn post_changes(
    session: &SpotifySession,
    id: &str,
    changes: &ListChanges,
) -> anyhow::Result<Value> {
    let revision = edit(session, id, changes).await?;
    Ok(json!({ "snapshot_id": hex::encode(revision) }))
}

fn reorder_op(body: &Value, total: i32) -> anyhow::Result<Op> {
    let start = body["range_start"].as_i64().unwrap_or(-1);
    // Only a missing length means one item; any other non-integer is refused.
    let length = match body.get("range_length") {
        None | Some(Value::Null) => 1,
        Some(length) => length.as_i64().unwrap_or(-1),
    };
    let before = body["insert_before"].as_i64().unwrap_or(-1);
    if start < 0
        || length < 1
        || start.saturating_add(length) > i64::from(total)
        || before < 0
        || before > i64::from(total)
        || (before > start && before < start + length)
    {
        return Err(api_error(StatusCode::BAD_REQUEST, "Invalid playlist move"));
    }
    let mut movement = librespot_protocol::playlist4_external::Mov::new();
    movement.set_from_index(start as i32);
    movement.set_length(length as i32);
    movement.set_to_index(before as i32);
    let mut op = Op::new();
    op.set_kind(Kind::MOV);
    op.mov = MessageField::some(movement);
    Ok(op)
}

fn check_snapshot(body: &Value, revision: &[u8]) -> anyhow::Result<()> {
    if let Some(snapshot) = body["snapshot_id"].as_str().filter(|v| !v.is_empty()) {
        if snapshot != hex::encode(revision) {
            return Err(api_error(
                StatusCode::CONFLICT,
                "The playlist changed. Reload it before editing tracks.",
            ));
        }
    }
    Ok(())
}

pub async fn reorder_items(
    session: &SpotifySession,
    id: &str,
    body: Option<&Value>,
) -> anyhow::Result<Value> {
    let body = body.ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "Missing playlist move"))?;
    let current = fetch_playlist(session, id, 0, 1).await?;
    check_snapshot(body, current.revision())?;
    let op = reorder_op(body, current.length())?;
    post_changes(
        session,
        id,
        &list_changes(session, current.revision(), vec![op]),
    )
    .await
}

fn body_uris(body: Option<&Value>, key: &str) -> Vec<Value> {
    body.and_then(|body| body[key].as_array())
        .cloned()
        .unwrap_or_default()
}

/// The uris an add request names; each must be a Spotify uri.
fn added_uris(body: Option<&Value>) -> anyhow::Result<Vec<String>> {
    let uris: Vec<String> = body_uris(body, "uris")
        .iter()
        .filter_map(|uri| uri.as_str().map(str::to_string))
        .collect();
    if uris.is_empty() {
        return Err(api_error(StatusCode::BAD_REQUEST, "No uris"));
    }
    if let Some(uri) = uris.iter().find(|uri| Uri::parse(uri).is_none()) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            format!("Unsupported uri {uri}"),
        ));
    }
    Ok(uris)
}

/// `POST playlists/{id}/items` with `{"uris": [...]}`, added at the end.
pub async fn add_items(
    session: &SpotifySession,
    id: &str,
    body: Option<&Value>,
) -> anyhow::Result<Value> {
    let uris = added_uris(body)?;
    let current = fetch_playlist(session, id, 0, 1).await?;
    let items = uris.iter().map(|uri| item(uri, true, None)).collect();
    let changes = list_changes(session, current.revision(), vec![add_op(items, None)]);
    post_changes(session, id, &changes).await
}

/// The positions to remove, last first so earlier removals keep later
/// positions valid. An entry without positions removes every occurrence; a
/// given position that holds another track is skipped.
fn removal_positions(entries: &[Value], contents: &[String]) -> Vec<(i32, String)> {
    let mut positions = Vec::new();
    for entry in entries {
        let Some(uri) = entry["uri"].as_str() else {
            continue;
        };
        match entry["positions"].as_array() {
            Some(given) => positions.extend(
                given
                    .iter()
                    .filter_map(Value::as_u64)
                    .filter(|position| {
                        usize::try_from(*position)
                            .ok()
                            .and_then(|position| contents.get(position))
                            .is_some_and(|listed| listed == uri)
                    })
                    .map(|position| (position as i32, uri.to_string())),
            ),
            None if entry.get("positions").is_some() => continue,
            None => positions.extend(
                contents
                    .iter()
                    .enumerate()
                    .filter(|(_, listed)| *listed == uri)
                    .map(|(position, _)| (position as i32, uri.to_string())),
            ),
        }
    }
    positions.sort_by_key(|(position, _)| std::cmp::Reverse(*position));
    positions.dedup();
    positions
}

/// `DELETE playlists/{id}/items` with `{"items": [{"uri", "positions"?}]}`.
pub async fn remove_items(
    session: &SpotifySession,
    id: &str,
    body: Option<&Value>,
) -> anyhow::Result<Value> {
    let mut entries = body_uris(body, "items");
    if entries.is_empty() {
        entries = body_uris(body, "tracks");
    }
    // The whole list in one read, so a given position is checked against the
    // track it holds in the revision the edit is based on.
    let current = fetch_playlist(session, id, 0, WHOLE_LIST).await?;
    let contents: Vec<String> = current
        .contents
        .items
        .iter()
        .map(|item| item.uri().to_string())
        .collect();
    check_snapshot(body.unwrap_or(&Value::Null), current.revision())?;
    let positions = removal_positions(&entries, &contents);
    if positions.is_empty() && entries.iter().any(|entry| entry.get("positions").is_some()) {
        return Err(api_error(
            StatusCode::CONFLICT,
            "The selected playlist row has changed.",
        ));
    }
    let ops: Vec<Op> = positions
        .into_iter()
        .map(|(position, uri)| remove_op(position, &uri))
        .collect();
    if ops.is_empty() {
        return Ok(json!({ "snapshot_id": hex::encode(current.revision()) }));
    }
    let changes = list_changes(session, current.revision(), ops);
    post_changes(session, id, &changes).await
}

/// `POST me/playlists`: a new playlist, put at the top of the user's list.
pub async fn create(session: &SpotifySession, body: Option<&Value>) -> anyhow::Result<Value> {
    let name = body
        .and_then(|body| body["name"].as_str())
        .unwrap_or("New Playlist");
    let description = body
        .and_then(|body| body["description"].as_str())
        .filter(|description| !description.is_empty());
    let public = body
        .and_then(|body| body["public"].as_bool())
        .unwrap_or(true);
    let mut raw = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut raw);
    let id = SpotifyId::from_raw(&raw)
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "Invalid new id"))?
        .to_base62();
    let changes = list_changes(
        session,
        NEW_PLAYLIST_REVISION,
        vec![rename_op(name, description)],
    );
    let revision = edit(session, &id, &changes).await?;
    add_to_rootlist(session, &json::uri("playlist", &id), Some(public)).await?;
    Ok(created_playlist(
        &id,
        name,
        description,
        &session.username(),
        &revision,
    ))
}

/// The answer to `POST me/playlists`: what was sent, at the revision Spotify
/// gave back.
fn created_playlist(
    id: &str,
    name: &str,
    description: Option<&str>,
    owner: &str,
    revision: &[u8],
) -> Value {
    let mut attributes = ListAttributes::new();
    attributes.set_name(name.to_string());
    if let Some(description) = description {
        attributes.set_description(description.to_string());
    }
    simplified_playlist(id, &attributes, 0, owner, revision)
}

async fn add_to_rootlist(
    session: &SpotifySession,
    uri: &str,
    public: Option<bool>,
) -> anyhow::Result<()> {
    let current = rootlist(session, true).await?;
    let changes = list_changes(
        session,
        current.revision(),
        vec![add_op(vec![item(uri, true, public)], Some(0))],
    );
    post_rootlist(session, &changes).await
}

/// Sends an edit of the user's list, which is read again next time, even
/// after a failed or timed-out edit that may have landed.
async fn post_rootlist(session: &SpotifySession, changes: &ListChanges) -> anyhow::Result<()> {
    let sent = session.api().post_rootlist_changes(changes).await;
    forget_rootlist(session).await;
    sent?;
    Ok(())
}

/// Follows a playlist: adds it to the user's list.
pub async fn list(session: &SpotifySession, uri: &str) -> anyhow::Result<()> {
    add_to_rootlist(session, uri, Some(true)).await
}

/// Unfollows a playlist: removes it from the user's list.
pub async fn unlist(session: &SpotifySession, uri: &str) -> anyhow::Result<()> {
    let current = rootlist(session, true).await?;
    let Some(index) = current
        .contents
        .items
        .iter()
        .position(|item| item.uri() == uri)
    else {
        return Ok(());
    };
    let changes = list_changes(
        session,
        current.revision(),
        vec![remove_op(index as i32, uri)],
    );
    post_rootlist(session, &changes).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(items: &[(&str, Option<i32>)]) -> SelectedListContent {
        let mut content = SelectedListContent::new();
        for (uri, status) in items {
            let mut item = Item::new();
            item.set_uri(uri.to_string());
            content.contents.mut_or_insert_default().items.push(item);
            if let Some(status) = status {
                let mut meta = MetaItem::new();
                meta.set_status_code(*status);
                content
                    .contents
                    .mut_or_insert_default()
                    .meta_items
                    .push(meta);
            }
        }
        content
    }

    #[test]
    fn a_playlist_the_list_reports_as_failed_is_not_listed_anywhere() {
        let content = listed(&[
            ("spotify:playlist:a", Some(200)),
            ("spotify:playlist:gone", Some(404)),
            ("spotify:start-group:f:Folder", Some(200)),
            ("spotify:playlist:b", None),
        ]);
        let ids: Vec<&str> = listed_playlists(&content)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, ["a", "b"]);
    }

    #[test]
    fn a_new_playlist_answers_with_its_description_and_revision() {
        let created = created_playlist("x", "Mix", Some("For runs"), "me", &[1, 2]);
        assert_eq!(created["description"], "For runs");
        assert_eq!(created["snapshot_id"], "0102");
        assert_eq!(created["name"], "Mix");
    }

    #[tokio::test]
    async fn a_playlist_edit_forgets_the_users_list_even_when_it_fails() {
        let session = SpotifySession::unconnected();
        *session.caches().rootlist.0.lock().await =
            Some((SelectedListContent::new(), Instant::now()));
        let changes = ListChanges::new();
        let sent = edit(&session, "37i9dQZF1DXcBWIGoYBM5M", &changes).await;
        assert!(sent.is_err(), "an unconnected session reaches nobody");
        assert!(session.caches().rootlist.0.lock().await.is_none());
    }

    #[test]
    fn removals_run_from_the_last_position() {
        let contents = vec!["a".to_string(), "b".to_string(), "a".to_string()];
        let entries = vec![
            json!({ "uri": "a" }),
            json!({ "uri": "b", "positions": [1] }),
        ];
        assert_eq!(
            removal_positions(&entries, &contents),
            vec![
                (2, "a".to_string()),
                (1, "b".to_string()),
                (0, "a".to_string())
            ]
        );
    }

    #[test]
    fn a_position_that_holds_another_track_is_not_removed() {
        let contents = vec!["a".to_string(), "b".to_string()];
        let entries = vec![json!({ "uri": "a", "positions": [1, 0, 7] })];
        assert_eq!(
            removal_positions(&entries, &contents),
            vec![(0, "a".to_string())]
        );
    }

    #[test]
    fn removing_a_duplicate_only_removes_the_requested_occurrence() {
        let contents = vec!["a".to_owned(), "b".to_owned(), "a".to_owned()];
        let entries = [json!({"uri":"a", "positions":[2]})];
        assert_eq!(
            removal_positions(&entries, &contents),
            vec![(2, "a".to_owned())]
        );
        assert!(removal_positions(&[json!({"uri":"a","positions":[]})], &contents).is_empty());
        let request = json!({"snapshot_id":"0102"});
        assert!(check_snapshot(&request, &[1, 2]).is_ok());
        assert!(check_snapshot(&request, &[1, 3]).is_err());
    }

    #[test]
    fn a_local_uri_becomes_a_local_track() {
        let track = local_track("spotify:local:Some+Artist:Album:My+Song%21:215");
        assert_eq!(track["name"], "My Song!");
        assert_eq!(track["artists"][0]["name"], "Some Artist");
        assert_eq!(track["duration_ms"], 215_000);
        let parsed: rspotify_model::FullTrack = serde_json::from_value(track).unwrap();
        assert!(parsed.is_local);
    }

    #[test]
    fn a_hostile_local_uri_still_becomes_a_track() {
        let duration = |uri: &str| local_track(uri)["duration_ms"].clone();
        assert_eq!(
            duration("spotify:local:a:b:c:9223372036854775"),
            9_223_372_036_854_775_000i64
        );
        for unknown in [
            "spotify:local:a:b:c:9223372036854776",
            "spotify:local:a:b:c:9223372036854775807",
            "spotify:local:a:b:c:99999999999999999999",
            "spotify:local:a:b:c:-5",
            "spotify:local:a:b:c:-9223372036854775808",
            "spotify:local:a:b:c:1.5",
            "spotify:local:a:b:c:",
            "spotify:local:a:b:c",
            "spotify:local",
            "",
        ] {
            assert_eq!(duration(unknown), 0, "{unknown:?}");
        }
        let broken = local_track("spotify:local:%FF:%ZZ:%:1");
        assert_eq!(broken["artists"][0]["name"], "\u{fffd}");
        assert_eq!(broken["album"]["name"], "%ZZ");
        assert_eq!(broken["name"], "%");
    }

    #[test]
    fn an_ampersand_in_a_local_uri_stays_in_the_name() {
        let track = local_track("spotify:local:AC&DC:Back+in+Black:Hells+Bells+&+more:312");
        assert_eq!(track["artists"][0]["name"], "AC&DC");
        assert_eq!(track["name"], "Hells Bells & more");
        assert_eq!(track["duration_ms"], 312_000);
        let encoded = local_track("spotify:local:AC%26DC:a=b:c:1");
        assert_eq!(encoded["artists"][0]["name"], "AC&DC");
        assert_eq!(encoded["album"]["name"], "a=b");
    }

    #[test]
    fn a_move_must_stay_inside_the_playlist() {
        let op = |start: i64, length: i64, before: i64, total: i32| {
            reorder_op(
                &json!({ "range_start": start, "range_length": length, "insert_before": before }),
                total,
            )
        };
        let moved = op(0, 2, 3, 3).unwrap();
        assert_eq!(
            (
                moved.mov.from_index(),
                moved.mov.length(),
                moved.mov.to_index()
            ),
            (0, 2, 3)
        );
        assert!(op(2, 1, 0, 3).is_ok());
        assert!(op(0, 1, 0, 3).is_ok(), "a move onto its own start");
        for (start, length, before, total) in [
            (-1, 1, 0, 3),
            (0, 0, 0, 3),
            (0, -1, 0, 3),
            (0, 4, 0, 3),
            (3, 1, 0, 3),
            (0, 1, -1, 3),
            (0, 1, 4, 3),
            (0, 3, 1, 3),
            (0, 1, 0, 0),
            (0, 1, 0, -1),
            (i64::MAX, 1, 0, 3),
            (0, i64::MAX, 0, 3),
            (0, 1, i64::MAX, 3),
            (i64::MIN, i64::MIN, i64::MIN, 3),
            (i64::MAX, i64::MAX, i64::MAX, i32::MAX),
            (1, i64::MAX, 2, i32::MAX),
        ] {
            assert!(
                op(start, length, before, total).is_err(),
                "{start} {length} {before} {total}"
            );
        }
        for body in [
            json!({}),
            json!({ "range_start": "0", "insert_before": 1 }),
            json!({ "range_start": 0.5, "insert_before": 1 }),
            json!({ "range_start": 0, "insert_before": null }),
            json!({ "range_start": 18446744073709551615u64, "insert_before": 1 }),
        ] {
            assert!(reorder_op(&body, 3).is_err(), "{body}");
        }
    }

    #[test]
    fn a_move_length_that_is_no_whole_number_is_refused() {
        let op = |length: Value| {
            reorder_op(
                &json!({ "range_start": 0, "range_length": length, "insert_before": 3 }),
                3,
            )
        };
        assert_eq!(op(json!(null)).unwrap().mov.length(), 1, "the default");
        assert_eq!(op(json!(2)).unwrap().mov.length(), 2);
        for length in [
            json!("2"),
            json!(1.5),
            json!(18446744073709551615u64),
            json!([2]),
            json!(true),
        ] {
            assert!(op(length.clone()).is_err(), "{length}");
        }
    }

    #[test]
    fn only_spotify_uris_are_added_to_a_playlist() {
        let added = |uris: Value| added_uris(Some(&json!({ "uris": uris })));
        assert_eq!(
            added(json!([
                "spotify:track:a",
                "spotify:local:Artist:Album:Song:215"
            ]))
            .unwrap(),
            vec!["spotify:track:a", "spotify:local:Artist:Album:Song:215"]
        );
        for refused in [
            json!([""]),
            json!(["spotify:track:"]),
            json!(["spotify:track:a", "spotify::b"]),
            json!(["https://open.spotify.com/track/a"]),
            json!([]),
            json!("spotify:track:a"),
            json!(null),
        ] {
            assert!(added(refused.clone()).is_err(), "{refused}");
        }
        assert!(added_uris(None).is_err(), "no body");
    }

    #[test]
    fn a_position_outside_the_playlist_removes_nothing() {
        let contents = vec!["spotify:track:a".to_string(), "spotify:track:b".to_string()];
        let entries = [
            json!({ "uri": "spotify:track:a", "positions": [2, 99, 18446744073709551615u64, -1, 0.5, "0", null] }),
            json!({ "uri": "spotify:track:b", "positions": "1" }),
            json!({ "uri": 7 }),
            json!({ "positions": [0] }),
            json!(null),
        ];
        assert_eq!(removal_positions(&entries, &contents), vec![]);
    }

    #[test]
    fn a_playlist_deserializes_as_a_simplified_playlist() {
        let mut attributes = ListAttributes::new();
        attributes.set_name("Mix".into());
        let value = simplified_playlist("37i9dQZF1DXcBWIGoYBM5M", &attributes, 7, "jay", &[1, 2]);
        let playlist: rspotify_model::SimplifiedPlaylist = serde_json::from_value(value).unwrap();
        assert_eq!(playlist.name, "Mix");
        assert_eq!(playlist.items.total, 7);
    }

    #[test]
    fn a_revision_is_written_as_lowercase_hex() {
        let revision = [0x00, 0x0f, 0xab];
        let value = simplified_playlist("x", &ListAttributes::new(), 0, "jay", &revision);
        assert_eq!(value["snapshot_id"], "000fab");
        assert!(check_snapshot(&json!({ "snapshot_id": "000fab" }), &revision).is_ok());
    }

    #[test]
    fn sized_pictures_are_listed_largest_first() {
        let mut attributes = ListAttributes::new();
        for (name, url) in [("small", "s"), ("xlarge", "x"), ("default", "d")] {
            let mut picture = librespot_protocol::playlist4_external::PictureSize::new();
            picture.set_target_name(name.to_string());
            picture.set_url(url.to_string());
            attributes.picture_size.push(picture);
        }
        let images = playlist_images(&attributes);
        let urls: Vec<&str> = images
            .as_array()
            .unwrap()
            .iter()
            .map(|image| image["url"].as_str().unwrap())
            .collect();
        assert_eq!(urls, vec!["x", "d", "s"]);
        assert_eq!(images[0]["width"], 1280);
    }

    #[test]
    fn a_bare_picture_id_becomes_a_cdn_image_and_none_is_empty() {
        let mut attributes = ListAttributes::new();
        assert_eq!(playlist_images(&attributes), json!([]));
        attributes.set_picture(vec![0xab, 0xcd]);
        assert_eq!(
            playlist_images(&attributes)[0]["url"],
            "https://i.scdn.co/image/abcd"
        );
    }

    #[test]
    fn an_add_goes_to_the_end_or_to_an_index() {
        let at_end = add_op(vec![item("spotify:track:a", false, None)], None);
        assert_eq!(at_end.kind(), Kind::ADD);
        assert!(at_end.add.add_last());
        assert!(!at_end.add.has_from_index());
        let at_top = add_op(vec![], Some(0));
        assert!(at_top.add.has_from_index());
        assert_eq!(at_top.add.from_index(), 0);
        assert_eq!(at_end.add.items[0].uri(), "spotify:track:a");
    }

    #[test]
    fn a_removal_takes_one_item_at_its_position() {
        let op = remove_op(4, "spotify:track:a");
        assert_eq!(op.kind(), Kind::REM);
        assert_eq!(op.rem.from_index(), 4);
        assert_eq!(op.rem.length(), 1);
        assert_eq!(op.rem.items[0].uri(), "spotify:track:a");
    }

    #[test]
    fn a_rename_sets_only_the_given_attributes() {
        let op = rename_op("Road Trip", None);
        assert_eq!(op.kind(), Kind::UPDATE_LIST_ATTRIBUTES);
        let values = &op.update_list_attributes.new_attributes.values;
        assert_eq!(values.name(), "Road Trip");
        assert!(!values.has_description());
    }

    #[test]
    fn a_playlist_id_must_be_base62() {
        assert!(playlist_id("37i9dQZF1DXcBWIGoYBM5M").is_ok());
        assert!(playlist_id("not-an-id!").is_err());
    }

    #[test]
    fn prop_local_track_keeps_ampersands_and_never_has_negative_duration() {
        use crate::prop;
        use rand::Rng;

        const TEXT_CHARS: &[char] = &['a', 'B', '0', '&', ' ', '-', '_', '.', 'ą'];
        prop::check("playlists_local_track", |rng, case| {
            let artist = prop::string_from(rng, TEXT_CHARS, 16);
            let album = prop::string_from(rng, TEXT_CHARS, 16);
            let title = prop::string_from(rng, TEXT_CHARS, 16);
            let secs_str = match rng.random_range(0..4) {
                0 => prop::edge_i64(rng).to_string(),
                1 => prop::edge_u64(rng).to_string(),
                2 => rng.random_range(0..=36_000).to_string(),
                _ => prop::hostile_string(rng, 10),
            };
            let encode = |s: &str| s.replace(' ', "+");
            let uri = format!(
                "spotify:local:{}:{}:{}:{}",
                encode(&artist),
                encode(&album),
                encode(&title),
                secs_str
            );
            let track = local_track(&uri);
            assert_eq!(track["artists"][0]["name"], artist, "case {case}");
            assert_eq!(track["album"]["name"], album, "case {case}");
            assert_eq!(track["name"], title, "case {case}");
            assert_eq!(track["external_ids"], json!({}), "case {case}");
            assert_eq!(track["popularity"], 0, "case {case}");
            let duration = track["duration_ms"].as_i64().expect("duration_ms is i64");
            assert!(duration >= 0, "case {case}: negative duration {duration}");
            let expected = secs_str
                .parse::<i64>()
                .ok()
                .and_then(|s| s.checked_mul(1000))
                .filter(|d| *d >= 0)
                .unwrap_or(0);
            assert_eq!(duration, expected, "case {case}: secs={secs_str:?}");
        });
    }

    #[test]
    fn prop_reorder_op_accepts_only_in_bounds_whole_number_moves() {
        use crate::prop;
        use rand::Rng;

        prop::check("playlists_reorder_op", |rng, case| {
            let total = rng.random_range(0i32..=25);
            let start = rng.random_range(-3i64..=30);
            let before = rng.random_range(-3i64..=30);
            let (len_value, parsed_len) = match rng.random_range(0..6) {
                0 => (None, Some(1i64)),
                1 => (Some(Value::Null), Some(1i64)),
                2 => {
                    let n = rng.random_range(-2i64..=30);
                    (Some(json!(n)), Some(n))
                }
                3 => (Some(json!("2")), None),
                4 => (Some(json!(1.5)), None),
                _ => (Some(json!(u64::MAX)), None),
            };
            let mut body = json!({ "range_start": start, "insert_before": before });
            if let Some(value) = len_value {
                body["range_length"] = value;
            }
            let valid = parsed_len.is_some_and(|len| {
                start >= 0
                    && len >= 1
                    && start.saturating_add(len) <= i64::from(total)
                    && before >= 0
                    && before <= i64::from(total)
                    && !(before > start && before < start + len)
            });
            let result = reorder_op(&body, total);
            assert_eq!(
                result.is_ok(),
                valid,
                "case {case}: total={total} body={body}"
            );
        });
    }

    #[test]
    fn prop_removal_positions_are_strictly_descending_and_match_contents() {
        use crate::prop;
        use rand::Rng;

        const TRACKS: &[&str] = &[
            "spotify:track:a",
            "spotify:track:b",
            "spotify:track:c",
            "spotify:track:d",
        ];
        prop::check("playlists_removal_positions", |rng, case| {
            let len = rng.random_range(0..=20);
            let contents: Vec<String> = (0..len)
                .map(|_| (*prop::pick(rng, TRACKS)).to_string())
                .collect();
            let entry_count = rng.random_range(0..=8);
            let entries: Vec<Value> = (0..entry_count)
                .map(|_| {
                    let uri = *prop::pick(rng, TRACKS);
                    match rng.random_range(0..3) {
                        0 => json!({ "uri": uri }),
                        1 => {
                            let pos_count = rng.random_range(0..=5);
                            let positions: Vec<u64> = (0..pos_count)
                                .map(|_| rng.random_range(0..=(len as u64 + 3)))
                                .collect();
                            json!({ "uri": uri, "positions": positions })
                        }
                        _ => json!({ "uri": uri, "positions": "bad" }),
                    }
                })
                .collect();
            let removals = removal_positions(&entries, &contents);
            let expected: Vec<(i32, String)> = (0..contents.len())
                .rev()
                .filter(|&idx| {
                    let track = &contents[idx];
                    entries.iter().any(|entry| {
                        entry["uri"].as_str() == Some(track.as_str())
                            && match entry.get("positions") {
                                None => true,
                                Some(Value::Array(list)) => {
                                    list.iter().any(|p| p.as_u64() == Some(idx as u64))
                                }
                                Some(_) => false,
                            }
                    })
                })
                .map(|idx| (idx as i32, contents[idx].clone()))
                .collect();
            assert_eq!(removals, expected, "case {case}: removals mismatch");
            for window in removals.windows(2) {
                assert!(
                    window[0].0 > window[1].0,
                    "case {case}: must be strictly descending: {removals:?}"
                );
            }
            for (pos, uri) in &removals {
                assert_eq!(
                    contents.get(*pos as usize).map(String::as_str),
                    Some(uri.as_str()),
                    "case {case}: position {pos} does not hold {uri}"
                );
            }
        });
    }
}
