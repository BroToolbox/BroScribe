//! Tests and quantitative wire-byte benchmarks for NBR (Neon Byte Reduction) HTTP
//! optimizations across Google Calendar/People, Microsoft Graph, idle keep-alive, and
//! transport hardening. All data is synthetic.

use super::microsoft_tests::Accounts;
use super::*;

fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xedb8_8320
            } else {
                c >> 1
            };
        }
        *slot = c;
    }
    table
}

/// Valid RFC 1952 gzip wrapping `data` in RFC 1951 stored blocks (no extra test crate).
fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let table = crc32_table();
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc = table[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc = !crc;

    let mut out = Vec::with_capacity(data.len() + 32);
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff]);
    if data.is_empty() {
        out.push(0x01);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(!0u16).to_le_bytes());
    } else {
        let chunks: Vec<&[u8]> = data.chunks(65_535).collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            let bfinal = u8::from(idx + 1 == chunks.len());
            out.push(bfinal);
            let len = chunk.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(chunk);
        }
    }
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

/// Valid RFC 1952 gzip of `total_len` zero bytes using RFC 1951 fixed Huffman backreferences
/// (~160:1 compression ratio: 17 MiB expands from ~112 KiB on the wire).
fn gzip_zeros(total_len: usize) -> Vec<u8> {
    assert!(total_len > 0);
    let table = crc32_table();
    let mut crc = 0xffff_ffffu32;
    for _ in 0..total_len {
        crc = table[(crc & 0xff) as usize] ^ (crc >> 8);
    }
    crc = !crc;

    let mut out = Vec::with_capacity(total_len / 128 + 64);
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff]);
    let mut bit_buf = 0u32;
    let mut bit_len = 0u8;
    let push_lsb = |val: u32, count: u8, bit_buf: &mut u32, bit_len: &mut u8, dst: &mut Vec<u8>| {
        *bit_buf |= val << *bit_len;
        *bit_len += count;
        while *bit_len >= 8 {
            dst.push((*bit_buf & 0xff) as u8);
            *bit_buf >>= 8;
            *bit_len -= 8;
        }
    };
    let push_huff =
        |code: u32, count: u8, bit_buf: &mut u32, bit_len: &mut u8, dst: &mut Vec<u8>| {
            let mut rev = 0u32;
            for i in 0..count {
                if (code >> (count - 1 - i)) & 1 != 0 {
                    rev |= 1 << i;
                }
            }
            push_lsb(rev, count, bit_buf, bit_len, dst);
        };

    // BFINAL=1, BTYPE=01 (fixed Huffman).
    push_lsb(0b011, 3, &mut bit_buf, &mut bit_len, &mut out);
    // Literal 0x00 -> 8-bit fixed Huffman code 00110000 (0x30).
    push_huff(0x30, 8, &mut bit_buf, &mut bit_len, &mut out);
    let mut emitted = 1usize;
    while total_len - emitted >= 258 {
        // Length 258 = symbol 285 -> 8-bit code 11000101 (197), dist 1 = 5-bit code 00000.
        push_huff(197, 8, &mut bit_buf, &mut bit_len, &mut out);
        push_huff(0, 5, &mut bit_buf, &mut bit_len, &mut out);
        emitted += 258;
    }
    while emitted < total_len {
        push_huff(0x30, 8, &mut bit_buf, &mut bit_len, &mut out);
        emitted += 1;
    }
    // End of block = symbol 256 -> 7-bit code 0000000.
    push_huff(0, 7, &mut bit_buf, &mut bit_len, &mut out);
    if bit_len > 0 {
        out.push((bit_buf & 0xff) as u8);
    }
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(total_len as u32).to_le_bytes());
    out
}

fn synthetic_google_event(id: &str, start: chrono::DateTime<Utc>) -> Value {
    json!({
        "id": id,
        "status": "confirmed",
        "summary": format!("Synthetic planning {id}"),
        "start": {"dateTime": start.to_rfc3339()},
        "end": {"dateTime": (start + Delta::hours(1)).to_rfc3339()},
        "hangoutLink": format!("https://meet.google.com/synthetic-{id}"),
        "iCalUID": format!("{id}@example.invalid"),
        "originalStartTime": {"dateTime": start.to_rfc3339()},
        "attendees": [
            {"displayName": "Mira Example", "email": "mira@example.invalid", "responseStatus": "accepted"},
            {"displayName": "Casey Example", "email": "casey@example.invalid", "responseStatus": "accepted"}
        ]
    })
}

#[test]
fn google_etag_304_hit_snapped_window_and_fence_invalidation() {
    const WORK: &str = "work@example.invalid";
    let id = IntegrationId::Google;
    let base_hour = Utc::now()
        .date_naive()
        .and_hms_opt(10, 0, 0)
        .unwrap()
        .and_utc();
    let event_time = base_hour + Delta::hours(2);
    let primary_etag = Arc::new(Mutex::new("\"etag-primary-v1\"".to_owned()));
    let work_etag = Arc::new(Mutex::new("\"etag-work-v1\"".to_owned()));
    let work_summary = Arc::new(Mutex::new("Work sync v1".to_owned()));
    let work_gone = Arc::new(AtomicBool::new(false));
    let (p_tag, w_tag, w_sum, w_gone) = (
        primary_etag.clone(),
        work_etag.clone(),
        work_summary.clone(),
        work_gone.clone(),
    );

    let server = Server::new(move |r| {
        if let Some(resp) = google_identity_fixture(r) {
            if r.target.starts_with("/api/users/me/calendarList?") {
                return reply(
                    200,
                    json!({"items":[
                        {"id":GOOGLE_CALENDAR,"summary":"Reader Example","primary":true,"accessRole":"owner"},
                        {"id":WORK,"summary":"Work","accessRole":"reader"}
                    ]}),
                );
            }
            return resp;
        }
        if r.target
            .contains("/calendars/reader%40example.invalid/events?")
        {
            let tag = p_tag.lock().unwrap().clone();
            if r.header("if-none-match") == Some(tag.as_str()) {
                return reply_empty(304).with_header("ETag", tag);
            }
            let items: Vec<Value> = (0..12)
                .map(|n| synthetic_google_event(&format!("p-{n}"), event_time + Delta::hours(n)))
                .collect();
            return reply(200, json!({"items": items})).with_header("ETag", tag);
        }
        if r.target
            .contains("/calendars/work%40example.invalid/events?")
        {
            if w_gone.load(Ordering::SeqCst) {
                return reply(404, json!({"error":{"code":404}}));
            }
            let tag = w_tag.lock().unwrap().clone();
            if r.header("if-none-match") == Some(tag.as_str()) {
                return reply_empty(304).with_header("ETag", tag);
            }
            let mut ev = synthetic_google_event("work-1", event_time);
            ev["summary"] = json!(w_sum.lock().unwrap().clone());
            return reply(200, json!({"items": [ev]})).with_header("ETag", tag);
        }
        panic!("unexpected request: {}", r.target)
    });

    let tmp = tempfile::tempdir().unwrap();
    let i = google_selecting(tmp.path(), &server, &[GOOGLE_CALENDAR, WORK]);

    // 1. Initial sync at 10:12:34 -> snaps to [D-1 10:00:00Z, D+30 11:00:00Z].
    let t1 = base_hour + Delta::minutes(12) + Delta::seconds(34);
    server.reset_wire_bytes();
    let first = i
        .sync_calendar(id, t1 - Delta::days(1), t1 + Delta::days(30))
        .unwrap();
    assert_eq!(first.events.len(), 13);
    let (_, first_rx) = server.wire_bytes();
    {
        let reqs = server.requests.lock().unwrap();
        let ev_req = reqs
            .iter()
            .find(|r| r.target.contains("reader%40example.invalid/events?"))
            .unwrap();
        let q = ev_req.query();
        assert_eq!(q["maxResults"], "2500");
        assert!(q["fields"].starts_with("etag,items("));
        assert!(q["fields"].contains("start(dateTime,date),end(dateTime,date)"));
        assert!(q["fields"].contains("originalStartTime(dateTime,date)"));
        assert_eq!(q["timeMin"], (base_hour - Delta::days(1)).to_rfc3339());
        assert_eq!(
            q["timeMax"],
            (base_hour + Delta::days(30) + Delta::hours(1)).to_rfc3339()
        );
        assert_eq!(ev_req.header("accept"), Some("application/json"));
        assert_eq!(ev_req.header("prefer"), None);
        assert_eq!(ev_req.header("if-none-match"), None);
        assert!(
            ev_req
                .header("accept-encoding")
                .is_some_and(|v| v.contains("gzip"))
        );
    }

    // 2. Second sync 35 minutes later in the SAME UTC hour -> identical snapped URL + If-None-Match -> 304!
    let t2 = base_hour + Delta::minutes(47) + Delta::seconds(5);
    let before_reqs = server.requests.lock().unwrap().len();
    server.reset_wire_bytes();
    let second = i
        .sync_calendar(id, t2 - Delta::days(1), t2 + Delta::days(30))
        .unwrap();
    let (_, second_rx) = server.wire_bytes();
    assert_eq!(second.events, first.events);
    assert!(
        second_rx * 10 < first_rx,
        "304 re-sync should save >90% RX wire bytes (first={first_rx}, second={second_rx})"
    );
    {
        let reqs = server.requests.lock().unwrap();
        assert_eq!(
            reqs[before_reqs].header("if-none-match"),
            Some("\"etag-primary-v1\"")
        );
        assert_eq!(
            reqs[before_reqs + 1].header("if-none-match"),
            Some("\"etag-work-v1\"")
        );
    }

    // 3. Partial change: primary stays 304 while work updates to v2 (200 OK).
    *work_etag.lock().unwrap() = "\"etag-work-v2\"".into();
    *work_summary.lock().unwrap() = "Work sync v2".into();
    let third = i
        .sync_calendar(id, t2 - Delta::days(1), t2 + Delta::days(30))
        .unwrap();
    assert_eq!(third.events.len(), 13);
    assert!(
        third
            .events
            .iter()
            .any(|e| e.title.as_deref() == Some("Work sync v2"))
    );

    // 4. Different UTC hour window -> must NOT send If-None-Match.
    let t3 = base_hour + Delta::hours(2) + Delta::minutes(5);
    let before_reqs = server.requests.lock().unwrap().len();
    i.sync_calendar(id, t3 - Delta::days(1), t3 + Delta::days(30))
        .unwrap();
    {
        let reqs = server.requests.lock().unwrap();
        assert!(
            reqs[before_reqs..]
                .iter()
                .all(|r| r.header("if-none-match").is_none()),
            "changed time window must not reuse old ETag"
        );
    }

    // 5. Partial loss (work 404) while primary hits 304: work is withdrawn, selection_generation
    // bumps, primary events are restamped, and the following sync still hits 304 on primary!
    work_gone.store(true, Ordering::SeqCst);
    let after_loss = i
        .sync_calendar(id, t3 - Delta::days(1), t3 + Delta::days(30))
        .unwrap();
    assert_eq!(after_loss.events.len(), 12);
    let live = i.google_authority().unwrap().unwrap();
    assert_eq!(live.selection_generation, 1);
    assert!(after_loss.events.iter().all(|e| e.google == Some(live)));
    let before_reqs = server.requests.lock().unwrap().len();
    let after_loss_304 = i
        .sync_calendar(id, t3 - Delta::days(1), t3 + Delta::days(30))
        .unwrap();
    assert_eq!(after_loss_304.events, after_loss.events);
    assert_eq!(
        server.requests.lock().unwrap()[before_reqs].header("if-none-match"),
        Some("\"etag-primary-v1\"")
    );

    // 6. Reselecting calendars bumps selection_generation and drops calendar.json -> no old ETag.
    let catalog = i.google_calendars().unwrap();
    i.configure_google_calendars(catalog.authority, &[GOOGLE_CALENDAR.into()])
        .unwrap();
    let before_reqs = server.requests.lock().unwrap().len();
    i.sync_calendar(id, t3 - Delta::days(1), t3 + Delta::days(30))
        .unwrap();
    assert_eq!(
        server.requests.lock().unwrap()[before_reqs].header("if-none-match"),
        None,
        "reselection must invalidate cached ETag"
    );

    // 7. Even if calendar.json somehow survived a generation bump on disk, the fence refuses old ETag!
    let state_path = account_dir(tmp.path(), id).join(STATE_FILE);
    let mut state: AccountState = crate::store::read_json_opt(&state_path).unwrap().unwrap();
    state.generation += 1;
    write_json_private(&state_path, &state).unwrap();
    let before_reqs = server.requests.lock().unwrap().len();
    i.sync_calendar(id, t3 - Delta::days(1), t3 + Delta::days(30))
        .unwrap();
    assert_eq!(
        server.requests.lock().unwrap()[before_reqs].header("if-none-match"),
        None,
        "account generation mismatch must never reuse cached ETag"
    );
}

#[test]
fn google_people_fields_exact_email_early_stop_and_403_probe_are_narrow() {
    let id = IntegrationId::Google;
    let server = Server::new(|r| {
        if r.target
            .starts_with("/directory/people:searchDirectoryPeople?")
        {
            let q = r.query();
            assert_eq!(q["readMask"], "names,emailAddresses,photos");
            assert_eq!(
                q["fields"],
                "people(resourceName,names/displayName,emailAddresses/value,photos/url),nextPageToken"
            );
            assert_eq!(r.header("accept"), Some("application/json"));
            assert_eq!(r.header("prefer"), None);
            if q.contains_key("pageToken") {
                return reply(
                    200,
                    json!({"people":[{"resourceName":"people/p2","names":[{"displayName":"Other Example"}],"emailAddresses":[{"value":"other@example.invalid"}]}]}),
                );
            }
            return reply(
                200,
                json!({
                    "people": [{"resourceName":"people/p1","names":[{"displayName":"Mira Example"}],"emailAddresses":[{"value":"mira@example.invalid"}],"photos":[{"url":"https://lh3.googleusercontent.com/synthetic"}]}],
                    "nextPageToken": "page-2"
                }),
            );
        }
        if r.target.contains("/calendars/unshared") {
            return reply(
                403,
                json!({"error":{"code":403,"errors":[{"reason":"forbidden"}]}}),
            );
        }
        if r.target.starts_with("/api/users/me/calendarList?") {
            // Return nextPageToken to verify the 403 probe strictly fetches 1 page!
            return reply(
                200,
                json!({"items":[{"id":"other@example.invalid"}],"nextPageToken":"must-not-follow"}),
            );
        }
        panic!("unexpected request: {}", r.target)
    });

    let tmp = tempfile::tempdir().unwrap();
    let i = google_selecting(tmp.path(), &server, &["unshared@example.invalid"]);

    // Full directory search follows pagination with narrowed fields.
    let all = i.directory(id, "mira@example.invalid").unwrap();
    assert_eq!(all.len(), 2);

    // Exact-email lookup uses pageSize=10 and stops after page 1 once exact email matches.
    let before = server.requests.lock().unwrap().len();
    let exact = i.directory_for_email(id, "MIRA@example.invalid").unwrap();
    assert_eq!(exact.len(), 1);
    let reqs = server.requests.lock().unwrap();
    assert_eq!(
        reqs.len() - before,
        1,
        "must stop after page 1 on exact match"
    );
    assert_eq!(reqs[before].query()["pageSize"], "10");
    drop(reqs);

    // 403 account-wide fallback probe requests maxResults=1&fields=items(id) and 1 page only.
    let before = server.requests.lock().unwrap().len();
    let now = Utc::now();
    let read = i
        .sync_calendar(id, now - Delta::days(1), now + Delta::days(1))
        .unwrap();
    assert!(read.events.is_empty());
    let reqs = server.requests.lock().unwrap();
    let probes: Vec<&Request> = reqs[before..]
        .iter()
        .filter(|r| r.target.starts_with("/api/users/me/calendarList?"))
        .collect();
    assert_eq!(probes.len(), 1, "403 probe must not paginate");
    assert_eq!(probes[0].query()["maxResults"], "1");
    assert_eq!(probes[0].query()["fields"], "items(id)");
    assert_eq!(probes[0].header("prefer"), None);
}

#[test]
fn google_sync_calendar_fenced_returns_exact_denial_stamp_without_rereading_later_reselection() {
    let id = IntegrationId::Google;
    let deny_all = Arc::new(AtomicBool::new(true));
    let deny_srv = deny_all.clone();
    let server = Server::new(move |r| {
        if r.target.starts_with("/api/users/me/calendarList?") {
            if deny_srv.load(Ordering::SeqCst) {
                return reply(
                    403,
                    json!({"error":{"code":403,"errors":[{"reason":"forbidden"}]}}),
                );
            }
            return reply(
                200,
                json!({"items":[
                    {"id":GOOGLE_CALENDAR,"summary":"Primary","primary":true,"accessRole":"owner"},
                    {"id":"work@example.invalid","summary":"Work","accessRole":"reader"}
                ]}),
            );
        }
        if r.target.contains("/events?") {
            if deny_srv.load(Ordering::SeqCst) {
                return reply(
                    403,
                    json!({"error":{"code":403,"errors":[{"reason":"forbidden"}]}}),
                );
            }
            return reply(200, json!({"items":[]}));
        }
        panic!("unexpected request: {}", r.target)
    });

    let tmp = tempfile::tempdir().unwrap();
    let i = google_selecting(tmp.path(), &server, &[GOOGLE_CALENDAR]);
    let before = i.account_state(id).unwrap();
    let now = Utc::now();

    // First account-wide 403 bumps selection_generation and returns that exact committed stamp.
    let first = i
        .sync_calendar_fenced(id, now - Delta::days(1), now + Delta::days(1))
        .unwrap_err();
    assert_eq!(first.error.code(), "forbidden");
    let after_first = i.account_state(id).unwrap();
    assert_eq!(
        after_first.selection_generation,
        before.selection_generation + 1
    );
    assert_eq!(
        first.denial_stamp,
        Some(GoogleCalendarStamp {
            generation: after_first.generation,
            selection_generation: after_first.selection_generation,
        })
    );

    // A repeated 403 on the already-denied selection keeps the same stamp and still returns it.
    let second = i
        .sync_calendar_fenced(id, now - Delta::days(1), now + Delta::days(1))
        .unwrap_err();
    assert_eq!(second.error.code(), "forbidden");
    assert_eq!(second.denial_stamp, first.denial_stamp);

    // Reselecting after the denial advances selection_generation past the returned denial_stamp.
    deny_all.store(false, Ordering::SeqCst);
    let catalog = i.google_calendars().unwrap();
    i.configure_google_calendars(catalog.authority, &["work@example.invalid".into()])
        .unwrap();
    let after_reselect = i.account_state(id).unwrap();
    assert_ne!(
        Some(GoogleCalendarStamp {
            generation: after_reselect.generation,
            selection_generation: after_reselect.selection_generation,
        }),
        first.denial_stamp
    );
}

#[test]
fn microsoft_graph_wire_headers_selects_groups_filter_and_refresh_identity() {
    let fail_group_filter_status = Arc::new(AtomicUsize::new(0));
    let fail_filter = fail_group_filter_status.clone();
    let groups_scope =
        "Calendars.Read User.Read User.ReadBasic.All Calendars.Read.Shared Group.Read.All";

    // Build a custom server asserting every Graph wire optimization directly.
    let grants = Arc::new(Mutex::new(groups_scope.to_owned()));
    let grants_srv = grants.clone();
    let server = Server::new(move |r| {
        if r.target == "/authorize" || r.target.starts_with("/authorize?") {
            return reply(200, json!({}));
        }
        if r.target == "/token" {
            return reply(
                200,
                json!({
                    "access_token": "ms-access",
                    "refresh_token": "ms-refresh",
                    "expires_in": 3600,
                    "scope": grants_srv.lock().unwrap().clone()
                }),
            );
        }
        // Every Graph JSON GET must request odata.metadata=none.
        assert_eq!(
            r.header("accept"),
            Some("application/json;odata.metadata=none"),
            "missing odata.metadata=none on {}",
            r.target
        );
        // Prefer: outlook.timezone="UTC" must ONLY be sent on calendarView!
        if r.target.contains("calendarView") {
            assert_eq!(
                r.header("prefer"),
                Some("outlook.timezone=\"UTC\""),
                "calendarView must send Prefer UTC timezone"
            );
            assert_eq!(r.query()["$top"], "1000");
            let now = Utc::now();
            return reply(
                200,
                json!({"value":[{"id":"ev-1","iCalUId":"uid-1","subject":"Synthetic sync","start":{"dateTime":now.to_rfc3339()},"end":{"dateTime":(now+Delta::hours(1)).to_rfc3339()}}]}),
            );
        }
        assert_eq!(
            r.header("prefer"),
            None,
            "Prefer must not be sent to non-calendarView endpoint {}",
            r.target
        );
        if r.target.starts_with("/api/me?") {
            return reply(
                200,
                json!({"id":"obj-1","displayName":"Reader","mail":"reader@example.invalid"}),
            );
        }
        if r.target.starts_with("/api/organization?") {
            return reply(
                200,
                json!({"value":[{"id":"tenant-1","displayName":"Example Org"}]}),
            );
        }
        if r.target.starts_with("/api/me/calendars?") {
            return reply(
                200,
                json!({"value":[
                    {"id":"own-cal","name":"Work","isDefaultCalendar":true,"owner":{"address":"reader@example.invalid"}},
                    {"id":"shared-cal","name":"Team","owner":{"address":"owner@example.invalid"}}
                ]}),
            );
        }
        if r.target
            .starts_with("/api/me/memberOf/microsoft.graph.group?")
        {
            let status = fail_filter.load(Ordering::SeqCst);
            if status != 0 && r.query().contains_key("$filter") {
                return reply(
                    status as u16,
                    json!({"error":{"code":"Request_UnsupportedQuery"}}),
                );
            }
            return reply(
                200,
                json!({"value":[
                    {"id":"unified-1","displayName":"Product","groupTypes":["Unified"],"mail":"product@example.invalid"},
                    {"id":"sec-1","displayName":"Security Group","groupTypes":[],"mail":null}
                ]}),
            );
        }
        if r.target.starts_with("/directory/users?") {
            // Include nextLink to verify verify_incremental(Directory) stops at 1 page ($top=1)!
            return reply(
                200,
                json!({
                    "value":[{"id":"u-1","displayName":"Mira Example","mail":"mira@example.invalid"}],
                    "@odata.nextLink": format!("http://{}/directory/users?page=2", r.host)
                }),
            );
        }
        if r.target.starts_with("/directory/me/people?") {
            return reply(
                200,
                json!({
                    "value":[{"id":"p-1","displayName":"Mira Example","userPrincipalName":"mira@example.invalid","scoredEmailAddresses":[{"address":"mira-alias@example.invalid"}]}],
                    "@odata.nextLink": format!("http://{}/directory/me/people?page=2", r.host)
                }),
            );
        }
        reply(200, json!({"id":"ok"}))
    });

    let tmp = tempfile::tempdir().unwrap();
    let secrets = Arc::new(FakeSecretStore::default());
    let i = facade(
        tmp.path(),
        IntegrationId::MicrosoftGraph,
        &server,
        secrets.clone(),
        Arc::new(CallbackBrowser::default()),
        Arc::new(|_| {}),
    );

    // 1. Login calls full /me and /organization selects.
    let account = i
        .add_account(IntegrationId::MicrosoftGraph, &LoginAttemptId::generate())
        .unwrap();
    {
        let reqs = server.requests.lock().unwrap();
        let me = reqs
            .iter()
            .find(|r| r.target.starts_with("/api/me?"))
            .unwrap();
        let org = reqs
            .iter()
            .find(|r| r.target.starts_with("/api/organization?"))
            .unwrap();
        assert_eq!(
            me.query()["$select"],
            "id,displayName,mail,userPrincipalName"
        );
        assert_eq!(org.query()["$select"], "id,displayName");
    }

    // 2. Grant optional Shared, Groups, Directory (verifies verify_incremental(Directory) uses $top=1 & 1 page).
    let account = i
        .grant_account_permission(
            &account.account,
            account.generation,
            AccountPermission::SharedCalendars,
            &LoginAttemptId::generate(),
        )
        .unwrap();
    let account = i
        .grant_account_permission(
            &account.account,
            account.generation,
            AccountPermission::Microsoft365Groups,
            &LoginAttemptId::generate(),
        )
        .unwrap();
    let before_dir_grant = server.requests.lock().unwrap().len();
    let account = i
        .grant_account_permission(
            &account.account,
            account.generation,
            AccountPermission::Directory,
            &LoginAttemptId::generate(),
        )
        .unwrap();
    {
        let reqs = server.requests.lock().unwrap();
        let dir_checks: Vec<&Request> = reqs[before_dir_grant..]
            .iter()
            .filter(|r| r.target.starts_with("/directory/users?"))
            .collect();
        assert_eq!(
            dir_checks.len(),
            1,
            "verify_incremental(Directory) must fetch 1 page"
        );
        assert_eq!(dir_checks[0].query()["$top"], "1");
    }

    // 3. List calendars verifies server-side Unified group filter + ConsistencyLevel: eventual + client-side guard.
    let before_list = server.requests.lock().unwrap().len();
    let catalog = i.list_calendars(&account.account).unwrap();
    assert!(catalog.calendars.iter().any(
        |c| matches!(&c.target, CalendarTarget::Group { group_id } if group_id == "unified-1")
    ));
    assert!(
        !catalog.calendars.iter().any(
            |c| matches!(&c.target, CalendarTarget::Group { group_id } if group_id == "sec-1")
        )
    );
    {
        let reqs = server.requests.lock().unwrap();
        let grp = reqs[before_list..]
            .iter()
            .find(|r| {
                r.target
                    .starts_with("/api/me/memberOf/microsoft.graph.group?")
            })
            .unwrap();
        assert_eq!(grp.query()["$top"], "999");
        assert_eq!(grp.query()["$filter"], "groupTypes/any(c:c eq 'Unified')");
        assert_eq!(grp.query()["$count"], "true");
        assert_eq!(grp.header("consistencylevel"), Some("eventual"));
    }

    // 4. Fallback on 400 and 501 from $filter on /me/memberOf/microsoft.graph.group.
    for status in [400usize, 501usize] {
        fail_group_filter_status.store(status, Ordering::SeqCst);
        let before = server.requests.lock().unwrap().len();
        let cat = i.list_calendars(&account.account).unwrap();
        assert!(cat.calendars.iter().any(
            |c| matches!(&c.target, CalendarTarget::Group { group_id } if group_id == "unified-1")
        ));
        assert!(!cat.calendars.iter().any(
            |c| matches!(&c.target, CalendarTarget::Group { group_id } if group_id == "sec-1")
        ));
        let reqs = server.requests.lock().unwrap();
        let grp_reqs: Vec<&Request> = reqs[before..]
            .iter()
            .filter(|r| {
                r.target
                    .starts_with("/api/me/memberOf/microsoft.graph.group?")
            })
            .collect();
        assert_eq!(grp_reqs.len(), 2, "must fall back once on HTTP {status}");
        assert!(grp_reqs[0].query().contains_key("$filter"));
        assert!(!grp_reqs[1].query().contains_key("$filter"));
        assert_eq!(grp_reqs[1].query()["$top"], "999");
        assert_eq!(grp_reqs[1].header("consistencylevel"), None);
    }
    fail_group_filter_status.store(0, Ordering::SeqCst);

    // 5. Select Own, RecipientShared, Delegated, Group -> verify responseStatus ONLY on Own!
    let targets = vec![
        CalendarTarget::Own {
            calendar_id: "own-cal".into(),
        },
        CalendarTarget::RecipientShared {
            calendar_id: "shared-cal".into(),
        },
        CalendarTarget::Delegated {
            mailbox: "boss@example.invalid".into(),
            calendar_id: None,
        },
        CalendarTarget::Group {
            group_id: "unified-1".into(),
        },
    ];
    let account = i
        .configure_calendars(
            &account.account,
            account.generation,
            account.selection_generation,
            &targets,
        )
        .unwrap();
    let before_sync = server.requests.lock().unwrap().len();
    let now = Utc::now();
    let sync = i
        .sync_account(
            &account.account,
            now - Delta::days(1),
            now + Delta::days(30),
        )
        .unwrap();
    assert_eq!(sync.outcome, AccountSyncOutcome::Available);
    {
        let reqs = server.requests.lock().unwrap();
        let views: Vec<&Request> = reqs[before_sync..]
            .iter()
            .filter(|r| r.target.contains("calendarView"))
            .collect();
        assert_eq!(views.len(), 4);
        assert!(views[0].query()["$select"].contains("responseStatus"));
        for shared_view in &views[1..] {
            assert!(
                !shared_view.query()["$select"].contains("responseStatus"),
                "non-Own route must omit responseStatus: {}",
                shared_view.target
            );
        }
    }

    // 6. Refresh identity check uses $select=id on both /me and /organization!
    let registry_path =
        account_dir(tmp.path(), IntegrationId::MicrosoftGraph).join("accounts.json");
    let mut registry: Value =
        serde_json::from_slice(&std::fs::read(&registry_path).unwrap()).unwrap();
    registry["accounts"][0]["view"]["last_refresh_at"] =
        json!((Utc::now() - Delta::days(2)).to_rfc3339());
    write_json_private(&registry_path, &registry).unwrap();
    let before_refresh = server.requests.lock().unwrap().len();
    i.keep_account_alive(&account.account).unwrap();
    {
        let reqs = server.requests.lock().unwrap();
        let me = reqs[before_refresh..]
            .iter()
            .find(|r| r.target.starts_with("/api/me?"))
            .unwrap();
        let org = reqs[before_refresh..]
            .iter()
            .find(|r| r.target.starts_with("/api/organization?"))
            .unwrap();
        assert_eq!(me.query()["$select"], "id");
        assert_eq!(org.query()["$select"], "id");
    }

    // 7. PeopleRead uses $select=id,displayName,userPrincipalName,scoredEmailAddresses and $top=1 for verify_incremental.
    *grants.lock().unwrap() =
        "Calendars.Read User.Read User.ReadBasic.All Calendars.Read.Shared Group.Read.All People.Read"
            .into();
    let mut cfg = IntegrationsConfig::load(tmp.path()).unwrap();
    cfg.integration
        .get_mut("microsoft-graph")
        .unwrap()
        .directory = GraphDirectory::PeopleRead;
    let people_service = Integrations::new(
        tmp.path(),
        authoritative(tmp.path(), cfg),
        secrets,
        Arc::new(CallbackBrowser::default()),
        Arc::new(|_| {}),
    )
    .unwrap()
    .with_endpoints(IntegrationId::MicrosoftGraph, server.endpoints());
    let before_people = server.requests.lock().unwrap().len();
    let account = people_service
        .grant_account_permission(
            &account.account,
            account.generation,
            AccountPermission::Directory,
            &LoginAttemptId::generate(),
        )
        .unwrap();
    let found = people_service
        .account_directory_for_email(&account.account, "mira@example.invalid")
        .unwrap();
    assert_eq!(found.people.len(), 1);
    assert_eq!(
        found.people[0].email.as_deref(),
        Some("mira@example.invalid")
    );
    let reqs = server.requests.lock().unwrap();
    let people_reqs: Vec<&Request> = reqs[before_people..]
        .iter()
        .filter(|r| r.target.starts_with("/directory/me/people?"))
        .collect();
    assert_eq!(people_reqs.len(), 2);
    assert_eq!(
        people_reqs[0].query()["$select"],
        "id,displayName,userPrincipalName,scoredEmailAddresses"
    );
    assert_eq!(people_reqs[0].query()["$top"], "1");
    assert_eq!(
        people_reqs[1].query()["$select"],
        "id,displayName,userPrincipalName,scoredEmailAddresses"
    );
    assert_eq!(people_reqs[1].query()["$top"], "10");
}

#[test]
fn microsoft_thumbnail_photo_prefers_120x120_and_falls_back_only_on_404() {
    let thumb_status = Arc::new(AtomicUsize::new(200));
    let full_status = Arc::new(AtomicUsize::new(200));
    let (ts, fs) = (thumb_status.clone(), full_status.clone());
    let server = Server::new(move |r| {
        if r.target == "/authorize" || r.target.starts_with("/authorize?") {
            return reply(200, json!({}));
        }
        if r.target == "/token" {
            return reply(200, token());
        }
        if let Some(resp) = microsoft_identity_fixture(r) {
            return resp;
        }
        if r.target.starts_with("/directory/users?") {
            return reply(
                200,
                json!({"value":[{"id":"u-mira","displayName":"Mira Example","mail":"mira@example.invalid"}]}),
            );
        }
        if r.target.ends_with("/users/u-mira/photos/120x120/$value") {
            assert_eq!(r.header("prefer"), None);
            assert!(r.header("accept").is_none_or(|a| !a.contains("json")));
            let s = ts.load(Ordering::SeqCst) as u16;
            return if s == 200 {
                reply_bytes(200, b"thumb-120x120".to_vec())
            } else {
                reply(s, json!({}))
            };
        }
        if r.target.ends_with("/users/u-mira/photo/$value") {
            let s = fs.load(Ordering::SeqCst) as u16;
            return if s == 200 {
                reply_bytes(200, b"full-photo".to_vec())
            } else {
                reply(s, json!({}))
            };
        }
        panic!("unexpected request: {}", r.target)
    });

    let tmp = tempfile::tempdir().unwrap();
    let secrets = Arc::new(FakeSecretStore::default());
    let i = facade(
        tmp.path(),
        IntegrationId::MicrosoftGraph,
        &server,
        secrets,
        Arc::new(CallbackBrowser::default()),
        Arc::new(|_| {}),
    );
    let account = i
        .add_account(IntegrationId::MicrosoftGraph, &LoginAttemptId::generate())
        .unwrap();
    let person = i
        .account_directory(&account.account, "Mira")
        .unwrap()
        .people
        .remove(0);
    assert!(
        person
            .photo_url
            .as_deref()
            .unwrap()
            .ends_with("/users/u-mira/photos/120x120/$value")
    );

    // 1. 200 on 120x120 -> uses thumbnail, NEVER requests full /photo/$value.
    let before = server.requests.lock().unwrap().len();
    let path = i
        .cache_account_photo(
            &account.account,
            account.generation,
            "p-123abc",
            &person,
            &|_| true,
        )
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"thumb-120x120");
    assert_eq!(server.requests.lock().unwrap().len() - before, 1);

    // 2. 404 on 120x120 -> falls back once to /photo/$value.
    thumb_status.store(404, Ordering::SeqCst);
    let before = server.requests.lock().unwrap().len();
    let path = i
        .cache_account_photo(
            &account.account,
            account.generation,
            "p-123abc",
            &person,
            &|_| true,
        )
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"full-photo");
    let reqs = server.requests.lock().unwrap();
    assert_eq!(reqs.len() - before, 2);
    assert!(reqs[before].target.ends_with("/photos/120x120/$value"));
    assert!(reqs[before + 1].target.ends_with("/photo/$value"));
    drop(reqs);

    // 3. 404 on both -> Ok(None).
    full_status.store(404, Ordering::SeqCst);
    assert!(
        i.cache_account_photo(
            &account.account,
            account.generation,
            "p-123abc",
            &person,
            &|_| true
        )
        .unwrap()
        .is_none()
    );

    // 4. Non-404 (403) on 120x120 -> fails immediately WITHOUT calling /photo/$value.
    thumb_status.store(403, Ordering::SeqCst);
    full_status.store(200, Ordering::SeqCst);
    let before = server.requests.lock().unwrap().len();
    assert_eq!(
        i.cache_account_photo(
            &account.account,
            account.generation,
            "p-123abc",
            &person,
            &|_| true
        )
        .unwrap_err()
        .code(),
        "forbidden"
    );
    assert_eq!(server.requests.lock().unwrap().len() - before, 1);
}

#[test]
fn idle_keep_alive_is_daily_only_while_api_calls_refresh_lazily() {
    // --- Google ---
    let server = Server::new(|r| {
        if r.target == "/token" {
            return reply(200, google_token());
        }
        if r.target.starts_with("/directory/") {
            return reply(200, json!({"people":[]}));
        }
        panic!("unexpected Google request: {}", r.target)
    });
    let tmp = tempfile::tempdir().unwrap();
    let id = IntegrationId::Google;
    let secrets = Arc::new(FakeSecretStore::default());
    // Expired access token (expires_at = 0), but refreshed 2 hours ago (< 24h).
    seed(tmp.path(), id, secrets.as_ref(), 0);
    let state_path = account_dir(tmp.path(), id).join(STATE_FILE);
    let mut state: AccountState = crate::store::read_json_opt(&state_path).unwrap().unwrap();
    state.last_refresh_at = Some(Utc::now() - Delta::hours(2));
    write_json_private(&state_path, &state).unwrap();
    let i = facade(
        tmp.path(),
        id,
        &server,
        secrets.clone(),
        Arc::new(FakeBrowserLauncher::default()),
        Arc::new(|_| {}),
    );
    // Repeated idle keep_alive calls send ZERO requests even though the access token expired!
    for _ in 0..5 {
        i.keep_alive(id).unwrap();
    }
    assert!(
        server.requests.lock().unwrap().is_empty(),
        "idle keep_alive must not refresh before 24h"
    );
    // A real API call DOES refresh lazily right before calling the API!
    i.directory(id, "Mira").unwrap();
    {
        let reqs = server.requests.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].target, "/token");
        assert!(reqs[1].target.starts_with("/directory/"));
    }
    // Aging last_refresh_at past 24h causes keep_alive to perform ONE quiet daily refresh.
    let mut state: AccountState = crate::store::read_json_opt(&state_path).unwrap().unwrap();
    state.last_refresh_at = Some(Utc::now() - Delta::hours(25));
    write_json_private(&state_path, &state).unwrap();
    let before = server.requests.lock().unwrap().len();
    i.keep_alive(id).unwrap();
    i.keep_alive(id).unwrap();
    assert_eq!(server.requests.lock().unwrap().len() - before, 1);

    // --- Microsoft ---
    let h = Accounts::new();
    let a = h.add("a");
    let a = h.select(
        &a,
        &[CalendarTarget::Own {
            calendar_id: "same-calendar".into(),
        }],
    );
    // Expire ONLY the access token (last_refresh_at is still recent from add_account).
    h.expire(&a.account);
    let before = h.server.requests.lock().unwrap().len();
    for _ in 0..5 {
        h.service.keep_account_alive(&a.account).unwrap();
    }
    assert_eq!(
        h.server.requests.lock().unwrap().len(),
        before,
        "idle Microsoft keep_account_alive must send 0 requests before 24h"
    );
    // Real API call refreshes lazily on expired access token!
    h.sync(&a.account);
    let reqs = h.server.requests.lock().unwrap();
    assert_eq!(
        reqs[before..]
            .iter()
            .filter(|r| r.target == "/token")
            .count(),
        1,
        "real Microsoft API call must still refresh lazily on expired access token"
    );
}

#[test]
fn http_transport_caps_decompressed_gzip_bombs_and_decompresses_valid_gzip() {
    let valid_json = br#"{"items":[{"id":"gzip-ok","summary":"Synthetic compressed"}]}"#;
    let valid_gz = gzip_stored(valid_json);
    let bomb_gz = gzip_zeros((16 << 20) + 4096);
    assert!(
        bomb_gz.len() < (1 << 20),
        "gzip bomb wire size should be tiny (got {} bytes)",
        bomb_gz.len()
    );

    let server = Server::new(move |r| {
        assert!(
            r.header("accept-encoding")
                .is_some_and(|v| v.contains("gzip")),
            "ureq must advertise Accept-Encoding: gzip"
        );
        if r.target == "/valid-gzip" {
            return reply_bytes(200, valid_gz.clone())
                .with_header("Content-Encoding", "gzip")
                .with_header("ETag", "\"gz-1\"");
        }
        if r.target == "/gzip-bomb" {
            return reply_bytes(200, bomb_gz.clone()).with_header("Content-Encoding", "gzip");
        }
        reply(404, json!({}))
    });

    let http = Http::new();
    let ok = http
        .get(&format!("{}/valid-gzip", server.base), None, &[], &[], None)
        .unwrap();
    assert_eq!(ok.status, 200);
    assert_eq!(ok.body, valid_json);
    assert_eq!(ok.etag.as_deref(), Some("\"gz-1\""));

    let bomb_err = match http.get(&format!("{}/gzip-bomb", server.base), None, &[], &[], None) {
        Err(e) => e,
        Ok(r) => panic!("expected gzip bomb rejection, got HTTP {}", r.status),
    };
    assert_eq!(bomb_err.code(), "transient");
    assert!(
        bomb_err.to_string().contains("reply too large"),
        "expected decompressed size rejection, got: {bomb_err}"
    );
}

#[test]
fn google_snapped_window_filters_events_to_exact_caller_interval_on_200_and_304() {
    let id = IntegrationId::Google;
    let base_hour = Utc::now()
        .date_naive()
        .and_hms_opt(10, 0, 0)
        .unwrap()
        .and_utc();
    // Caller asks for [10:15, next day 10:15]; snapped window is [10:00, next day 11:00].
    let from = base_hour + Delta::minutes(15);
    let to = base_hour + Delta::hours(24) + Delta::minutes(15);

    let make_event = |ev_id: &str, start: chrono::DateTime<Utc>, end: chrono::DateTime<Utc>| {
        json!({
            "id": ev_id,
            "status": "confirmed",
            "summary": format!("Synthetic {ev_id}"),
            "start": {"dateTime": start.to_rfc3339()},
            "end": {"dateTime": end.to_rfc3339()},
            "iCalUID": format!("{ev_id}@example.invalid"),
            "originalStartTime": {"dateTime": start.to_rfc3339()}
        })
    };
    let ev_before = make_event(
        "before-from",
        base_hour + Delta::minutes(5),
        base_hour + Delta::minutes(10),
    );
    let ev_in = make_event(
        "in-window",
        base_hour + Delta::hours(2),
        base_hour + Delta::hours(3),
    );
    let ev_after = make_event(
        "after-to",
        base_hour + Delta::hours(24) + Delta::minutes(30),
        base_hour + Delta::hours(24) + Delta::minutes(45),
    );

    let server = Server::new(move |r| {
        if r.target.contains("/events?") {
            if r.header("if-none-match") == Some("\"snapped-v1\"") {
                return reply_empty(304).with_header("ETag", "\"snapped-v1\"");
            }
            return reply(
                200,
                json!({
                    "etag": "\"snapped-v1\"",
                    "items": [ev_before.clone(), ev_in.clone(), ev_after.clone()]
                }),
            )
            .with_header("ETag", "\"snapped-v1\"");
        }
        panic!("unexpected request: {}", r.target)
    });

    let tmp = tempfile::tempdir().unwrap();
    let i = google_selecting(tmp.path(), &server, &[GOOGLE_CALENDAR]);
    let published_ids = || -> Vec<String> {
        let copy: CalendarCache =
            crate::store::read_json_opt(&account_dir(tmp.path(), id).join(CALENDAR_FILE))
                .unwrap()
                .unwrap();
        copy.events.into_iter().map(|e| e.id).collect()
    };

    // 1. 200 OK: events outside [from, to] (inside the snapped hour) are neither returned nor published.
    let first = i.sync_calendar(id, from, to).unwrap();
    let first_ids: Vec<&str> = first.events.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(first_ids, vec!["in-window"]);
    assert_eq!(published_ids(), vec!["in-window"]);

    // 2. 304 Not Modified for the same [from, to]: out-of-window events still do not leak!
    let before = server.requests.lock().unwrap().len();
    let second = i.sync_calendar(id, from, to).unwrap();
    assert_eq!(
        server.requests.lock().unwrap()[before].header("if-none-match"),
        Some("\"snapped-v1\"")
    );
    let second_ids: Vec<&str> = second.events.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(second_ids, vec!["in-window"]);
    assert_eq!(published_ids(), vec!["in-window"]);

    // 3. 304 Not Modified later in the SAME snapped hour (to advances to 10:45):
    //    `after-to` (10:30..10:45) now overlaps [from2, to2] and surfaces without a 200 refetch!
    let from2 = base_hour + Delta::minutes(45);
    let to2 = base_hour + Delta::hours(24) + Delta::minutes(45);
    let before = server.requests.lock().unwrap().len();
    let third = i.sync_calendar(id, from2, to2).unwrap();
    assert_eq!(
        server.requests.lock().unwrap()[before].header("if-none-match"),
        Some("\"snapped-v1\"")
    );
    let third_ids: Vec<&str> = third.events.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(third_ids, vec!["in-window", "after-to"]);
    assert_eq!(published_ids(), vec!["in-window", "after-to"]);
}

#[test]
fn google_answer_of_two_pages_keeps_no_etag() {
    let from = Utc::now()
        .date_naive()
        .and_time(Default::default())
        .and_utc();
    let to = from + Delta::days(1);
    let server = Server::new(move |r| {
        assert!(r.target.contains("/events?"), "{}", r.target);
        let mut page = json!({"etag":"\"page-etag\"","items":[]});
        if r.target.contains("pageToken=second") {
            page["items"] = json!([synthetic_google_event("second", from + Delta::hours(1))]);
        } else {
            page["nextPageToken"] = json!("second");
        }
        reply(200, page)
    });
    let tmp = tempfile::tempdir().unwrap();
    let i = google_selecting(tmp.path(), &server, &[GOOGLE_CALENDAR]);
    for _ in 0..2 {
        let read = i.sync_calendar(IntegrationId::Google, from, to).unwrap();
        assert_eq!(read.events.len(), 1);
    }
    // A "not modified" page one would hide a change on page two.
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests.iter().all(|r| r.header("if-none-match").is_none()));
}

#[test]
fn google_etag_uses_json_body_fallback_and_ignores_corrupt_cached_etags() {
    let id = IntegrationId::Google;
    let base_hour = Utc::now()
        .date_naive()
        .and_hms_opt(10, 0, 0)
        .unwrap()
        .and_utc();
    let from = base_hour;
    let to = base_hour + Delta::days(1);
    let ev = synthetic_google_event("body-etag-ev", base_hour + Delta::hours(1));

    let server = Server::new(move |r| {
        if r.target.contains("/events?") {
            if r.header("if-none-match") == Some("\"body-etag-v1\"") {
                return reply_empty(304);
            }
            // Intentionally omit HTTP ETag header; only JSON body carries `etag`.
            return reply(
                200,
                json!({"etag": "\"body-etag-v1\"", "items": [ev.clone()]}),
            );
        }
        panic!("unexpected request: {}", r.target)
    });

    let tmp = tempfile::tempdir().unwrap();
    let i = google_selecting(tmp.path(), &server, &[GOOGLE_CALENDAR]);

    // 1. Body `etag` fallback populates the cache and enables 304 on the next sync.
    let first = i.sync_calendar(id, from, to).unwrap();
    assert_eq!(first.events.len(), 1);
    let before = server.requests.lock().unwrap().len();
    let second = i.sync_calendar(id, from, to).unwrap();
    assert_eq!(second.events, first.events);
    assert_eq!(
        server.requests.lock().unwrap()[before].header("if-none-match"),
        Some("\"body-etag-v1\"")
    );

    // 2. Corrupt cached ETags in calendar.json are ignored cleanly (never fail sync),
    //    while valid RFC 9110 §8.8.3 entity-tags (including empty `""` and `W/""`) are accepted.
    let cal_path = account_dir(tmp.path(), id).join(CALENDAR_FILE);
    let long_tag = format!("\"{}\"", "a".repeat(520));
    for valid_etag in ["\"\"", "W/\"\"", "\"etag-v1\"", "W/\"etag-v1\"", "\"!#~\""] {
        assert!(
            crate::service::is_valid_http_etag(valid_etag),
            "RFC 9110 ETag {valid_etag:?} must be accepted"
        );
    }
    for bad_etag in [
        "\"bad\r\nX-Injected: 1\"",
        "\"a b\"",
        "\"a\tb\"",
        "\"caf\u{00e9}\"",
        "*",
        "",
        "\"",
        "W/\"",
        "w/\"weak\"",
        "unquoted-etag",
        "\"bad\"quote\"",
        long_tag.as_str(),
    ] {
        assert!(
            !crate::service::is_valid_http_etag(bad_etag),
            "invalid ETag {bad_etag:?} must be rejected"
        );
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&cal_path).unwrap()).unwrap();
        doc["google_sync"]["etags"][GOOGLE_CALENDAR] = json!(bad_etag);
        write_json_private(&cal_path, &doc).unwrap();

        let before = server.requests.lock().unwrap().len();
        let resynced = i.sync_calendar(id, from, to).unwrap();
        assert_eq!(resynced.events.len(), 1);
        assert_eq!(
            server.requests.lock().unwrap()[before].header("if-none-match"),
            None,
            "corrupt cached ETag {bad_etag:?} must be ignored instead of sent"
        );
    }
    for empty_etag in ["\"\"", "W/\"\""] {
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&cal_path).unwrap()).unwrap();
        doc["google_sync"]["etags"][GOOGLE_CALENDAR] = json!(empty_etag);
        write_json_private(&cal_path, &doc).unwrap();

        let before = server.requests.lock().unwrap().len();
        let resynced = i.sync_calendar(id, from, to).unwrap();
        assert_eq!(resynced.events.len(), 1);
        assert_eq!(
            server.requests.lock().unwrap()[before].header("if-none-match"),
            Some(empty_etag),
            "valid empty RFC 9110 ETag {empty_etag:?} must be forwarded in If-None-Match"
        );
    }
}

#[test]
fn calendar_page_size_falls_back_on_reply_too_large_and_408_is_transient() {
    let huge_gz = gzip_zeros((16 << 20) + 4096);
    let now = Utc::now();
    let from = now - Delta::hours(1);
    let to = now + Delta::days(1);
    let return_408 = Arc::new(AtomicBool::new(false));
    let return_408_srv = return_408.clone();

    // --- Google: maxResults=2500 hits 16 MiB BODY_LIMIT -> falls back to maxResults=250 ---
    let huge_google = huge_gz.clone();
    let g_ev = synthetic_google_event("fallback-google-ev", now + Delta::hours(1));
    let g_server = Server::new(move |r| {
        if r.target.contains("/events?") {
            if return_408_srv.load(Ordering::SeqCst) {
                return reply(408, json!({"error":{"code":408}}));
            }
            if r.query().get("maxResults").map(String::as_str) == Some("2500") {
                return reply_bytes(200, huge_google.clone())
                    .with_header("Content-Encoding", "gzip");
            }
            assert_eq!(r.query().get("maxResults").map(String::as_str), Some("250"));
            assert_eq!(r.header("if-none-match"), None);
            return reply(200, json!({"items": [g_ev.clone()]}))
                .with_header("ETag", "\"fallback-etag\"");
        }
        panic!("unexpected Google request: {}", r.target)
    });
    let g_tmp = tempfile::tempdir().unwrap();
    let g = google_selecting(g_tmp.path(), &g_server, &[GOOGLE_CALENDAR]);
    let synced = g.sync_calendar(IntegrationId::Google, from, to).unwrap();
    assert_eq!(synced.events.len(), 1);
    assert_eq!(synced.events[0].id, "fallback-google-ev");
    {
        let reqs = g_server.requests.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].query()["maxResults"], "2500");
        assert_eq!(reqs[1].query()["maxResults"], "250");
    }
    // HTTP 408 maps to IntegrationError::Transient.
    return_408.store(true, Ordering::SeqCst);
    assert_eq!(
        g.sync_calendar(IntegrationId::Google, from, to)
            .unwrap_err()
            .code(),
        "transient"
    );

    // --- Microsoft Graph: $top=1000 hits 16 MiB BODY_LIMIT -> falls back to $top=100 ---
    let ms_408 = Arc::new(AtomicBool::new(false));
    let ms_408_srv = ms_408.clone();
    let ms_server = Server::new(move |r| {
        if r.target == "/authorize" || r.target.starts_with("/authorize?") {
            return reply(200, json!({}));
        }
        if r.target == "/token" {
            return reply(200, token());
        }
        if let Some(resp) = microsoft_identity_fixture(r) {
            return resp;
        }
        if r.target.starts_with("/api/me/calendars?") {
            return reply(
                200,
                json!({"value":[{"id":"own-cal","name":"Work","isDefaultCalendar":true,"owner":{"address":"reader@example.invalid"}}]}),
            );
        }
        if r.target.contains("calendarView") {
            if ms_408_srv.load(Ordering::SeqCst) {
                return reply(408, json!({"error":{"code":"RequestTimeout"}}));
            }
            if r.query().get("$top").map(String::as_str) == Some("1000") {
                return reply_bytes(200, huge_gz.clone()).with_header("Content-Encoding", "gzip");
            }
            assert_eq!(r.query().get("$top").map(String::as_str), Some("100"));
            return reply(
                200,
                json!({"value":[{"id":"fallback-ms-ev","iCalUId":"uid-fb","subject":"Synthetic fallback","start":{"dateTime":(now + Delta::hours(1)).to_rfc3339()},"end":{"dateTime":(now + Delta::hours(2)).to_rfc3339()}}]}),
            );
        }
        reply(200, json!({"id":"ok"}))
    });
    let ms_tmp = tempfile::tempdir().unwrap();
    let ms = facade(
        ms_tmp.path(),
        IntegrationId::MicrosoftGraph,
        &ms_server,
        Arc::new(FakeSecretStore::default()),
        Arc::new(CallbackBrowser::default()),
        Arc::new(|_| {}),
    );
    let account = ms
        .add_account(IntegrationId::MicrosoftGraph, &LoginAttemptId::generate())
        .unwrap();
    let account = ms
        .configure_calendars(
            &account.account,
            account.generation,
            account.selection_generation,
            &[CalendarTarget::Own {
                calendar_id: "own-cal".into(),
            }],
        )
        .unwrap();
    let before = ms_server.requests.lock().unwrap().len();
    let sync = ms.sync_account(&account.account, from, to).unwrap();
    assert_eq!(sync.outcome, AccountSyncOutcome::Available);
    assert_eq!(sync.event_count, 1);
    {
        let reqs = ms_server.requests.lock().unwrap();
        let views: Vec<&Request> = reqs[before..]
            .iter()
            .filter(|r| r.target.contains("calendarView"))
            .collect();
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].query()["$top"], "1000");
        assert_eq!(views[1].query()["$top"], "100");
    }
    // HTTP 408 on MS Graph maps to transient target outcome.
    ms_408.store(true, Ordering::SeqCst);
    let sync_408 = ms.sync_account(&account.account, from, to).unwrap();
    assert_eq!(
        sync_408.targets[0].outcome,
        CalendarTargetOutcome::Error {
            code: "transient".into()
        }
    );
}

#[test]
fn microsoft_oauth_refresh_408_is_transient_and_retried_without_reauth() {
    let remaining_408 = Arc::new(AtomicUsize::new(0));
    let remaining_408_srv = remaining_408.clone();
    let server = Server::new(move |r| {
        if r.target == "/authorize" || r.target.starts_with("/authorize?") {
            return reply(200, json!({}));
        }
        if r.target == "/token" {
            let is_refresh = r
                .form()
                .get("grant_type")
                .is_some_and(|g| g == "refresh_token");
            if is_refresh {
                let left = remaining_408_srv
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok();
                if left {
                    return reply(408, json!({"error": "request_timeout"}));
                }
            }
            return reply(200, token());
        }
        if let Some(resp) = microsoft_identity_fixture(r) {
            return resp;
        }
        reply(200, json!({"id": "ok"}))
    });

    let tmp = tempfile::tempdir().unwrap();
    let secrets = Arc::new(FakeSecretStore::default());
    let ms = facade(
        tmp.path(),
        IntegrationId::MicrosoftGraph,
        &server,
        secrets.clone(),
        Arc::new(CallbackBrowser::default()),
        Arc::new(|_| {}),
    );
    let account = ms
        .add_account(IntegrationId::MicrosoftGraph, &LoginAttemptId::generate())
        .unwrap();

    let age_refresh = || {
        let prefix = format!(
            "integration/microsoft-graph/accounts/{}/tokens/",
            account.account.account_id
        );
        {
            let mut map = secrets.secrets.lock().unwrap();
            for (_, value) in map.iter_mut().filter(|(key, _)| key.starts_with(&prefix)) {
                let mut tok: Value = serde_json::from_str(value).unwrap();
                tok["expires_at"] = json!(0);
                *value = tok.to_string();
            }
        }
        let registry_path =
            account_dir(tmp.path(), IntegrationId::MicrosoftGraph).join("accounts.json");
        let mut registry: Value =
            serde_json::from_slice(&std::fs::read(&registry_path).unwrap()).unwrap();
        let slot = registry["accounts"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|slot| slot["view"]["account"]["account_id"] == json!(account.account.account_id))
            .unwrap();
        slot["view"]["last_refresh_at"] = json!((Utc::now() - Delta::days(2)).to_rfc3339());
        write_json_private(&registry_path, &registry).unwrap();
    };

    let account_status = || {
        ms.list_accounts(None)
            .unwrap()
            .into_iter()
            .find(|a| a.account == account.account)
            .unwrap()
            .status
    };

    // 1. Single HTTP 408 on token refresh is retried once and succeeds.
    age_refresh();
    remaining_408.store(1, Ordering::SeqCst);
    let before = server.requests.lock().unwrap().len();
    ms.keep_account_alive(&account.account).unwrap();
    let refresh_reqs = server.requests.lock().unwrap()[before..]
        .iter()
        .filter(|r| {
            r.target == "/token"
                && r.form()
                    .get("grant_type")
                    .is_some_and(|g| g == "refresh_token")
        })
        .count();
    assert_eq!(
        refresh_reqs, 2,
        "HTTP 408 during refresh must be retried once"
    );
    assert_eq!(account_status(), AccountStatus::Active);

    // 2. Repeated HTTP 408 fails as `transient` after 1 retry and never transitions to ReauthRequired.
    age_refresh();
    remaining_408.store(10, Ordering::SeqCst);
    let before = server.requests.lock().unwrap().len();
    let err = ms.keep_account_alive(&account.account).unwrap_err();
    assert_eq!(err.code(), "transient");
    let refresh_reqs = server.requests.lock().unwrap()[before..]
        .iter()
        .filter(|r| {
            r.target == "/token"
                && r.form()
                    .get("grant_type")
                    .is_some_and(|g| g == "refresh_token")
        })
        .count();
    assert_eq!(
        refresh_reqs, 2,
        "persistent HTTP 408 must attempt refresh + 1 retry"
    );
    assert_eq!(
        account_status(),
        AccountStatus::Active,
        "persistent HTTP 408 during refresh must NOT transition account to ReauthRequired"
    );

    // 3. Subsequent refresh succeeds once the provider stops timing out.
    remaining_408.store(0, Ordering::SeqCst);
    ms.keep_account_alive(&account.account).unwrap();
    assert_eq!(account_status(), AccountStatus::Active);
}

#[test]
fn directory_for_email_caps_pagination_at_two_pages_when_unmatched() {
    let page_num = Arc::new(AtomicUsize::new(0));
    let g_page = page_num.clone();
    let g_server = Server::new(move |r| {
        if r.target
            .starts_with("/directory/people:searchDirectoryPeople?")
        {
            let n = g_page.fetch_add(1, Ordering::SeqCst) + 1;
            return reply(
                200,
                json!({
                    "people": [{"resourceName": format!("people/p{n}"), "names": [{"displayName": "Other"}], "emailAddresses": [{"value": format!("other{n}@example.invalid")}]}],
                    "nextPageToken": format!("tok-{n}")
                }),
            );
        }
        panic!("unexpected Google request: {}", r.target)
    });
    let g_tmp = tempfile::tempdir().unwrap();
    let g = google_selecting(g_tmp.path(), &g_server, &[GOOGLE_CALENDAR]);
    let found = g
        .directory_for_email(IntegrationId::Google, "missing-alias@example.invalid")
        .unwrap();
    assert_eq!(found.len(), 2);
    assert_eq!(
        g_server.requests.lock().unwrap().len(),
        2,
        "Google directory_for_email must cap unmatched pagination at 2 pages"
    );

    let ms_page = Arc::new(AtomicUsize::new(0));
    let ms_page_srv = ms_page.clone();
    let ms_server = Server::new(move |r| {
        if r.target == "/authorize" || r.target.starts_with("/authorize?") {
            return reply(200, json!({}));
        }
        if r.target == "/token" {
            return reply(200, token());
        }
        if let Some(resp) = microsoft_identity_fixture(r) {
            return resp;
        }
        if r.target.starts_with("/directory/users?") {
            let n = ms_page_srv.fetch_add(1, Ordering::SeqCst) + 1;
            return reply(
                200,
                json!({
                    "value": [{"id": format!("u-{n}"), "displayName": "Other", "mail": format!("other{n}@example.invalid")}],
                    "@odata.nextLink": format!("http://{}/directory/users?page={}", r.host, n + 1)
                }),
            );
        }
        panic!("unexpected MS request: {}", r.target)
    });
    let ms_tmp = tempfile::tempdir().unwrap();
    let ms = facade(
        ms_tmp.path(),
        IntegrationId::MicrosoftGraph,
        &ms_server,
        Arc::new(FakeSecretStore::default()),
        Arc::new(CallbackBrowser::default()),
        Arc::new(|_| {}),
    );
    let account = ms
        .add_account(IntegrationId::MicrosoftGraph, &LoginAttemptId::generate())
        .unwrap();
    let before = ms_server.requests.lock().unwrap().len();
    let res = ms
        .account_directory_for_email(&account.account, "missing-alias@example.invalid")
        .unwrap();
    assert_eq!(res.people.len(), 2);
    assert_eq!(
        ms_server.requests.lock().unwrap().len() - before,
        2,
        "Microsoft directory_for_email must cap unmatched pagination at 2 pages"
    );
}

#[test]
#[ignore = "manual synthetic wire benchmark"]
fn nbr_24h_cycle_wire_byte_reduction_benchmark() {
    // Realistic 24-hour cycle comparing legacy (pre-NBR) vs optimized (post-NBR) HTTP wire
    // traffic across 1 Microsoft 365 account (Own + Shared + Denied shared route, directory,
    // groups, 2 avatar photos) and 1 Google Workspace account (primary calendar + re-sync +
    // People directory). Both run over real HTTP/1.1 TCP loopback with exact byte counting.
    let now = Utc::now()
        .date_naive()
        .and_hms_opt(10, 15, 0)
        .unwrap()
        .and_utc();
    let event_base = now + Delta::hours(2);
    let jwt = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.".to_owned() + &"a".repeat(1_850);
    let jwt_srv = jwt.clone();

    let ms_event_json = move |n: i64, include_odata: bool, include_response_status: bool| {
        let mut obj = json!({
            "id": format!("ms-ev-{n:03}"),
            "subject": format!("Synthetic planning review #{n}"),
            "start": {"dateTime": (event_base + Delta::hours(n)).to_rfc3339(), "timeZone": "UTC"},
            "end": {"dateTime": (event_base + Delta::hours(n) + Delta::minutes(45)).to_rfc3339(), "timeZone": "UTC"},
            "isCancelled": false,
            "isAllDay": false,
            "sensitivity": "normal",
            "iCalUId": format!("ms-uid-{n:03}@example.invalid"),
            "originalStart": (event_base + Delta::hours(n)).to_rfc3339(),
            "onlineMeeting": {"joinUrl": format!("https://teams.microsoft.com/l/meetup-join/synthetic-{n:03}")},
            "organizer": {"emailAddress": {"name": "Reader Example", "address": "reader@example.invalid"}},
            "attendees": [
                {"type":"required","emailAddress":{"name":"Mira Example","address":"mira@example.invalid"},"status":{"response":"accepted","time":"2026-12-10T09:00:00Z"}},
                {"type":"required","emailAddress":{"name":"Casey Example","address":"casey@example.invalid"},"status":{"response":"accepted","time":"2026-12-10T09:05:00Z"}}
            ]
        });
        if include_odata {
            obj["@odata.etag"] = json!(format!("W/\"DwAAABYAAACsyntheticEtagToken{n:04}==\""));
        }
        if include_response_status {
            obj["responseStatus"] = json!({"response":"accepted","time":"2026-12-10T09:00:00Z"});
        }
        obj
    };
    let google_event_json = move |n: i64, include_tz: bool| {
        let mut start = json!({"dateTime": (event_base + Delta::hours(n)).to_rfc3339()});
        let mut end =
            json!({"dateTime": (event_base + Delta::hours(n) + Delta::minutes(45)).to_rfc3339()});
        let mut orig = json!({"dateTime": (event_base + Delta::hours(n)).to_rfc3339()});
        if include_tz {
            start["timeZone"] = json!("America/Los_Angeles");
            end["timeZone"] = json!("America/Los_Angeles");
            orig["timeZone"] = json!("America/Los_Angeles");
        }
        json!({
            "id": format!("g-ev-{n:03}"),
            "status": "confirmed",
            "summary": format!("Synthetic Google sync #{n}"),
            "start": start,
            "end": end,
            "visibility": "default",
            "hangoutLink": format!("https://meet.google.com/syn-{n:03}"),
            "iCalUID": format!("g-uid-{n:03}@example.invalid"),
            "originalStartTime": orig,
            "attendees": [
                {"displayName":"Mira Example","email":"mira@example.invalid","responseStatus":"accepted"},
                {"displayName":"Casey Example","email":"casey@example.invalid","responseStatus":"accepted"}
            ]
        })
    };

    // Shared mock provider simulating realistic Graph + Google payload shapes responsive to
    // query params & headers ($select, $filter, $top, fields, Accept odata.metadata=none, If-None-Match).
    let server = Server::new(move |r| {
        if r.target == "/authorize" || r.target.starts_with("/authorize?") {
            return reply(200, json!({}));
        }
        if r.target == "/token" {
            let scope = if r.form().contains_key("client_secret") {
                google_grant().join(" ")
            } else {
                "Calendars.Read User.Read User.ReadBasic.All Calendars.Read.Shared Group.Read.All"
                    .into()
            };
            return reply(
                200,
                json!({
                    "access_token": jwt_srv,
                    "refresh_token": "synthetic-refresh-token-value",
                    "expires_in": 3600,
                    "scope": scope
                }),
            );
        }
        let no_meta = r
            .header("accept")
            .is_some_and(|a| a.contains("odata.metadata=none"));
        if r.target.starts_with("/api/me?") {
            let sel = r.query().get("$select").cloned().unwrap_or_default();
            let mut body = if sel == "id" {
                json!({"id":"obj-synthetic-1"})
            } else {
                json!({"id":"obj-synthetic-1","displayName":"Reader Example","mail":"reader@example.invalid","userPrincipalName":"reader@example.invalid"})
            };
            if !no_meta {
                body["@odata.context"] = json!(
                    "https://graph.microsoft.com/v1.0/$metadata#users(id,displayName,mail,userPrincipalName)/$entity"
                );
            }
            return reply(200, body);
        }
        if r.target.starts_with("/api/organization?") {
            let sel = r.query().get("$select").cloned().unwrap_or_default();
            let item = if sel == "id" {
                json!({"id":"tenant-synthetic-1"})
            } else {
                json!({"id":"tenant-synthetic-1","displayName":"Example Synthetic Corp"})
            };
            let mut body = json!({"value": [item]});
            if !no_meta {
                body["@odata.context"] = json!(
                    "https://graph.microsoft.com/v1.0/$metadata#organization(id,displayName)"
                );
            }
            return reply(200, body);
        }
        if r.target.starts_with("/api/me/calendars?") {
            return reply(
                200,
                json!({"value":[
                    {"id":"own-cal","name":"Work","isDefaultCalendar":true,"owner":{"address":"reader@example.invalid"}},
                    {"id":"shared-cal","name":"Team","owner":{"address":"team@example.invalid"}},
                    {"id":"denied-cal","name":"Revoked","owner":{"address":"old@example.invalid"}}
                ]}),
            );
        }
        if r.target.contains("/calendars/denied-cal/calendarView") {
            return reply(403, json!({"error":{"code":"ErrorAccessDenied"}}));
        }
        if r.target.contains("calendarView") {
            let q = r.query();
            let top: usize = q.get("$top").and_then(|s| s.parse().ok()).unwrap_or(100);
            let skip: usize = q.get("$skip").and_then(|s| s.parse().ok()).unwrap_or(0);
            let total = 120usize;
            let include_resp = q
                .get("$select")
                .is_some_and(|s| s.contains("responseStatus"));
            let end = (skip + top).min(total);
            let items: Vec<Value> = (skip..end)
                .map(|n| ms_event_json(n as i64, !no_meta, include_resp))
                .collect();
            let mut body = json!({"value": items});
            if !no_meta {
                body["@odata.context"] = json!(
                    "https://graph.microsoft.com/v1.0/$metadata#users('reader%40example.invalid')/calendars('own-cal')/calendarView"
                );
            }
            if end < total {
                let path = r
                    .target
                    .split_once('?')
                    .map(|(p, _)| p)
                    .unwrap_or(&r.target);
                body["@odata.nextLink"] = json!(format!(
                    "http://{}{path}?%24top={top}&%24skip={end}&%24select={}",
                    r.host,
                    q.get("$select").map(String::as_str).unwrap_or("")
                ));
            }
            return reply(200, body);
        }
        if r.target
            .starts_with("/api/me/memberOf/microsoft.graph.group?")
        {
            let filtered = r.query().contains_key("$filter");
            let mut groups: Vec<Value> = (0..3)
                .map(|n| {
                    json!({
                        "id": format!("unified-{n}"),
                        "displayName": format!("Team Unified {n}"),
                        "groupTypes": ["Unified"],
                        "mail": format!("team{n}@example.invalid")
                    })
                })
                .collect();
            if !filtered {
                for n in 0..40 {
                    groups.push(json!({
                        "id": format!("security-{n:02}"),
                        "displayName": format!("Enterprise Security Distribution Group {n:02}"),
                        "groupTypes": [],
                        "mail": format!("sec-group-{n:02}@example.invalid")
                    }));
                }
            }
            return reply(200, json!({"value": groups}));
        }
        if r.target.starts_with("/directory/me/people?") {
            let selected = r.query().contains_key("$select");
            let items: Vec<Value> = (0..10)
                .map(|n| {
                    if selected {
                        json!({
                            "id": format!("p-{n}"),
                            "displayName": format!("Colleague {n} Example"),
                            "userPrincipalName": format!("colleague{n}@example.invalid"),
                            "scoredEmailAddresses": [{"address": format!("colleague{n}@example.invalid"), "relevanceScore": 1.0}]
                        })
                    } else {
                        json!({
                            "id": format!("p-{n}"),
                            "displayName": format!("Colleague {n} Example"),
                            "givenName": format!("Colleague{n}"),
                            "surname": "Example",
                            "birthday": "",
                            "personNotes": "",
                            "isFavorite": false,
                            "jobTitle": "Senior Staff Systems Engineer",
                            "companyName": "Example Synthetic Corporation International",
                            "yomiCompany": "",
                            "department": "Core Platform Engineering Organization",
                            "officeLocation": "Building 42 Floor 7 Desk 123",
                            "profession": "Software Engineering",
                            "userPrincipalName": format!("colleague{n}@example.invalid"),
                            "imAddress": format!("sip:colleague{n}@example.invalid"),
                            "scoredEmailAddresses": [{"address": format!("colleague{n}@example.invalid"), "relevanceScore": 1.0}],
                            "phones": [{"type":"business","number":"+1-555-0100"}],
                            "postalAddresses": [{"street":"100 Synthetic Way","city":"Exampleville","state":"CA","countryOrRegion":"US","postalCode":"94000"}],
                            "websites": [],
                            "personType": {"class":"Person","subclass":"OrganizationUser"}
                        })
                    }
                })
                .collect();
            return reply(200, json!({"value": items}));
        }
        if r.target.starts_with("/directory/users?") {
            return reply(
                200,
                json!({"value":[
                    {"id":"u-1","displayName":"Mira Example","mail":"mira@example.invalid"},
                    {"id":"u-2","displayName":"Casey Example","mail":"casey@example.invalid"}
                ]}),
            );
        }
        if r.target.ends_with("/photos/120x120/$value") {
            return reply_bytes(200, vec![0xffu8; 6 * 1024]); // realistic 6 KB 120x120 JPEG
        }
        if r.target.ends_with("/photo/$value") {
            return reply_bytes(200, vec![0xffu8; 120 * 1024]); // realistic 120 KB full photo
        }
        if r.target.starts_with("/api/calendars/primary?") {
            return reply(
                200,
                json!({"id":GOOGLE_CALENDAR,"summary":"Reader Example"}),
            );
        }
        if r.target.starts_with("/api/users/me/calendarList?") {
            return reply(
                200,
                json!({"items":[{"id":GOOGLE_CALENDAR,"summary":"Reader Example","primary":true,"accessRole":"owner"}]}),
            );
        }
        if r.target
            .contains("/calendars/reader%40example.invalid/events?")
        {
            let tag = "\"google-bench-v1\"";
            if r.header("if-none-match") == Some(tag) {
                return reply_empty(304).with_header("ETag", tag);
            }
            let include_tz = !r.query()["fields"].contains("start(dateTime,date)");
            let items: Vec<Value> = (0..50).map(|n| google_event_json(n, include_tz)).collect();
            return reply(200, json!({"items": items})).with_header("ETag", tag);
        }
        if r.target
            .starts_with("/directory/people:searchDirectoryPeople?")
        {
            let narrowed = r.query().contains_key("fields");
            let people: Vec<Value> = (0..10)
                .map(|n| {
                    if narrowed {
                        json!({
                            "resourceName": format!("people/c{n}"),
                            "names": [{"displayName": format!("Colleague {n} Example")}],
                            "emailAddresses": [{"value": format!("colleague{n}@example.invalid")}],
                            "photos": [{"url": format!("https://lh3.googleusercontent.com/syn-{n}")}]
                        })
                    } else {
                        json!({
                            "resourceName": format!("people/c{n}"),
                            "etag": format!("%EgUBAi43LhoCAQc={n}"),
                            "names": [{"metadata":{"primary":true,"source":{"type":"DOMAIN_PROFILE","id":format!("id{n}")},"sourcePrimary":true},"displayName":format!("Colleague {n} Example"),"familyName":"Example","givenName":format!("Colleague {n}"),"displayNameLastFirst":format!("Example, Colleague {n}"),"unstructuredName":format!("Colleague {n} Example")}],
                            "emailAddresses": [{"metadata":{"primary":true,"verified":true,"source":{"type":"DOMAIN_PROFILE","id":format!("id{n}")},"sourcePrimary":true},"value":format!("colleague{n}@example.invalid")}],
                            "photos": [{"metadata":{"primary":true,"source":{"type":"DOMAIN_PROFILE","id":format!("id{n}")}},"url":format!("https://lh3.googleusercontent.com/syn-{n}"),"default":false}]
                        })
                    }
                })
                .collect();
            return reply(200, json!({"people": people}));
        }
        reply(200, json!({"id":"ok"}))
    });

    // === 1. Measure BASELINE (pre-NBR) 24h cycle wire bytes ===
    let http = Http::new();
    let measure = |f: &mut dyn FnMut()| -> usize {
        server.reset_wire_bytes();
        f();
        let (tx, rx) = server.wire_bytes();
        tx + rx
    };

    let base_idle_keep_alive = measure(&mut || {
        // Simulated idle 24h timeline `[0, 24h]` inclusive of the 24h daily boundary:
        // Pre-NBR refreshed eagerly every ~55 minutes (floor(1440/55) = 26 refreshes/provider):
        // MS (token + full /me + full /organization) + Google (token).
        for _ in 0..26 {
            http.post_form(
                &format!("{}/token", server.base),
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", "synthetic-refresh-token-value"),
                    ("client_id", "synthetic-client"),
                ],
            )
            .unwrap();
            http.get(
                &format!(
                    "{}/api/me?%24select=id%2CdisplayName%2Cmail%2CuserPrincipalName",
                    server.base
                ),
                Some(&jwt),
                &[],
                &[("Prefer", "outlook.timezone=\"UTC\"")],
                None,
            )
            .unwrap();
            http.get(
                &format!(
                    "{}/api/organization?%24select=id%2CdisplayName",
                    server.base
                ),
                Some(&jwt),
                &[],
                &[("Prefer", "outlook.timezone=\"UTC\"")],
                None,
            )
            .unwrap();
            http.post_form(
                &format!("{}/token", server.base),
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", "synthetic-refresh-token-value"),
                    ("client_id", "synthetic-client"),
                    ("client_secret", GOOGLE_CLIENT_SECRET),
                ],
            )
            .unwrap();
        }
    });

    let base_ms_sync_24h = measure(&mut || {
        // Pre-NBR: Partial account (Own + Shared + Denied route) re-synced 24x/day at $top=100,
        // with @odata metadata and responseStatus on shared route!
        let old_select = "id,subject,start,end,isCancelled,isAllDay,sensitivity,responseStatus,attendees,organizer,onlineMeeting,onlineMeetingUrl,iCalUId,originalStart";
        for _ in 0..24 {
            for cal in ["own-cal", "shared-cal"] {
                let mut url = format!(
                    "{}/api/me/calendars/{cal}/calendarView?{}",
                    server.base,
                    build_query(&[
                        ("startDateTime", &(now - Delta::days(1)).to_rfc3339()),
                        ("endDateTime", &(now + Delta::days(30)).to_rfc3339()),
                        ("$select", old_select),
                        ("$top", "100"),
                    ])
                );
                loop {
                    let r = http
                        .get(
                            &url,
                            Some(&jwt),
                            &[],
                            &[("Prefer", "outlook.timezone=\"UTC\"")],
                            None,
                        )
                        .unwrap();
                    let v: Value = r.json("bench").unwrap();
                    if let Some(next) = v.get("@odata.nextLink").and_then(Value::as_str) {
                        url = next.to_owned();
                    } else {
                        break;
                    }
                }
            }
            http.get(
                &format!("{}/api/me/calendars/denied-cal/calendarView", server.base),
                Some(&jwt),
                &[],
                &[("Prefer", "outlook.timezone=\"UTC\"")],
                None,
            )
            .unwrap();
        }
    });

    // Also measure a healthy (no-denied-route) MS 1x/day sync baseline so we prove BOTH
    // the healthy-account 24h reduction (>=65%) AND the denied-route account reduction!
    let base_ms_sync_healthy_1x = measure(&mut || {
        let old_select = "id,subject,start,end,isCancelled,isAllDay,sensitivity,responseStatus,attendees,organizer,onlineMeeting,onlineMeetingUrl,iCalUId,originalStart";
        for cal in ["own-cal", "shared-cal"] {
            let mut url = format!(
                "{}/api/me/calendars/{cal}/calendarView?{}",
                server.base,
                build_query(&[
                    ("startDateTime", &(now - Delta::days(1)).to_rfc3339()),
                    ("endDateTime", &(now + Delta::days(30)).to_rfc3339()),
                    ("$select", old_select),
                    ("$top", "100"),
                ])
            );
            loop {
                let r = http
                    .get(
                        &url,
                        Some(&jwt),
                        &[],
                        &[("Prefer", "outlook.timezone=\"UTC\"")],
                        None,
                    )
                    .unwrap();
                let v: Value = r.json("bench").unwrap();
                if let Some(next) = v.get("@odata.nextLink").and_then(Value::as_str) {
                    url = next.to_owned();
                } else {
                    break;
                }
            }
        }
    });

    let base_ms_groups_dir_photos = measure(&mut || {
        // Unfiltered /me/memberOf + /me/people without $select + 2 full /photo/$value downloads.
        http.get(
            &format!(
                "{}/api/me/memberOf/microsoft.graph.group?%24select=id%2CdisplayName%2CgroupTypes%2Cmail&%24top=100",
                server.base
            ),
            Some(&jwt),
            &[],
            &[("Prefer", "outlook.timezone=\"UTC\"")],
            None,
        )
        .unwrap();
        http.get(
            &format!(
                "{}/directory/me/people?%24search=%22Colleague%22&%24top=100",
                server.base
            ),
            Some(&jwt),
            &[],
            &[("Prefer", "outlook.timezone=\"UTC\"")],
            None,
        )
        .unwrap();
        for uid in ["u-1", "u-2"] {
            http.get(
                &format!("{}/directory/users/{uid}/photo/$value", server.base),
                Some(&jwt),
                &[],
                &[],
                None,
            )
            .unwrap();
        }
    });

    let base_google_24h = measure(&mut || {
        let old_fields = "items(id,status,summary,start,end,visibility,hangoutLink,conferenceData/entryPoints(entryPointType,uri),attendees(email,displayName,self,resource,responseStatus),iCalUID,originalStartTime),nextPageToken";
        // Initial sync + 1 unchanged re-sync within the hour (both full 200 downloads without ETag).
        for offset in [0i64, 25] {
            let t = now + Delta::minutes(offset);
            let url = format!(
                "{}/api/calendars/{}/events?{}",
                server.base,
                crate::encode::pct_encode(GOOGLE_CALENDAR),
                build_query(&[
                    ("timeMin", &(t - Delta::days(1)).to_rfc3339()),
                    ("timeMax", &(t + Delta::days(30)).to_rfc3339()),
                    ("singleEvents", "true"),
                    ("maxResults", "250"),
                    ("fields", old_fields),
                ])
            );
            http.get(
                &url,
                Some(&jwt),
                &[],
                &[("Prefer", "outlook.timezone=\"UTC\"")],
                None,
            )
            .unwrap();
        }
        // Unnarrowed Google People search.
        let people_url = format!(
            "{}/directory/people:searchDirectoryPeople?{}",
            server.base,
            build_query(&[
                ("query", "Colleague"),
                ("readMask", "names,emailAddresses,photos"),
                ("sources", "DIRECTORY_SOURCE_TYPE_DOMAIN_PROFILE"),
                ("pageSize", "100"),
            ])
        );
        http.get(
            &people_url,
            Some(&jwt),
            &[],
            &[("Prefer", "outlook.timezone=\"UTC\"")],
            None,
        )
        .unwrap();
    });

    let baseline_total =
        base_idle_keep_alive + base_ms_sync_24h + base_ms_groups_dir_photos + base_google_24h;

    // === 2. Measure OPTIMIZED (post-NBR) 24h cycle through REAL Integrations service ===
    let tmp = tempfile::tempdir().unwrap();
    let secrets = Arc::new(FakeSecretStore::default());
    let mut cfg = IntegrationsConfig::default();
    cfg.integration.insert("microsoft-graph".into(), settings());
    cfg.integration.insert("google".into(), settings());
    secrets
        .set(
            &client_secret_key(IntegrationId::Google),
            GOOGLE_CLIENT_SECRET,
        )
        .unwrap();
    let service = Integrations::new(
        tmp.path(),
        authoritative(tmp.path(), cfg.clone()),
        secrets.clone(),
        Arc::new(CallbackBrowser::default()),
        Arc::new(|_| {}),
    )
    .unwrap()
    .with_endpoints(IntegrationId::MicrosoftGraph, server.endpoints())
    .with_endpoints(IntegrationId::Google, server.endpoints());

    // Setup MS account (starting with the same 2 healthy readable routes as baseline)
    // and Google account.
    let ms = service
        .add_account(IntegrationId::MicrosoftGraph, &LoginAttemptId::generate())
        .unwrap();
    let ms = service
        .grant_account_permission(
            &ms.account,
            ms.generation,
            AccountPermission::SharedCalendars,
            &LoginAttemptId::generate(),
        )
        .unwrap();
    let ms = service
        .grant_account_permission(
            &ms.account,
            ms.generation,
            AccountPermission::Microsoft365Groups,
            &LoginAttemptId::generate(),
        )
        .unwrap();
    let ms = service
        .configure_calendars(
            &ms.account,
            ms.generation,
            ms.selection_generation,
            &[
                CalendarTarget::Own {
                    calendar_id: "own-cal".into(),
                },
                CalendarTarget::RecipientShared {
                    calendar_id: "shared-cal".into(),
                },
            ],
        )
        .unwrap();
    service
        .login(IntegrationId::Google, &LoginAttemptId::generate())
        .unwrap();
    let g_cat = service.google_calendars().unwrap();
    service
        .configure_google_calendars(g_cat.authority, &[GOOGLE_CALENDAR.into()])
        .unwrap();

    let ms_registry_path =
        account_dir(tmp.path(), IntegrationId::MicrosoftGraph).join("accounts.json");
    let google_state_path = account_dir(tmp.path(), IntegrationId::Google).join(STATE_FILE);
    let set_refresh_age_and_expire = |age: Delta| {
        let refreshed_at = Utc::now() - age;
        let mut registry: Value =
            serde_json::from_slice(&std::fs::read(&ms_registry_path).unwrap()).unwrap();
        registry["accounts"][0]["view"]["last_refresh_at"] = json!(refreshed_at.to_rfc3339());
        let ms_secret_key = registry["accounts"][0]["secret_key"]
            .as_str()
            .unwrap()
            .to_owned();
        write_json_private(&ms_registry_path, &registry).unwrap();

        let mut google_state: AccountState = crate::store::read_json_opt(&google_state_path)
            .unwrap()
            .unwrap();
        google_state.last_refresh_at = Some(refreshed_at);
        let google_secret_key = google_state
            .secret_key
            .clone()
            .unwrap_or_else(|| tokens_secret_key(IntegrationId::Google));
        write_json_private(&google_state_path, &google_state).unwrap();

        let mut store = secrets.secrets.lock().unwrap();
        for key in [&ms_secret_key, &google_secret_key] {
            let entry = store.get_mut(key).unwrap();
            let mut token: Value = serde_json::from_str(entry).unwrap();
            token["expires_at"] = json!(0);
            *entry = token.to_string();
        }
    };

    // 2a. Idle keep_alive across the exact same 24h timeline `[0, 24h]` inclusive of the
    // 24-hour daily refresh boundary:
    // - 25 checks before 24h (even with expired access tokens) -> 0 refreshes.
    // - Crossing the 24h boundary -> 1 real daily refresh per account (MS: /token + narrowed
    //   $select=id /me & /organization; Google: /token).
    // - Follow-up check right after -> 0 extra refreshes.
    set_refresh_age_and_expire(Delta::hours(2));
    let opt_idle_keep_alive = measure(&mut || {
        let reqs_start = server.requests.lock().unwrap().len();
        for _ in 0..25 {
            service.keep_account_alive(&ms.account).unwrap();
            service.keep_alive(IntegrationId::Google).unwrap();
        }
        assert_eq!(
            server.requests.lock().unwrap().len(),
            reqs_start,
            "idle keep-alive checks before 24h must send 0 requests even with expired access tokens"
        );

        // Advance simulated timeline across the 24-hour daily refresh boundary.
        set_refresh_age_and_expire(Delta::hours(24) + Delta::seconds(1));
        service.keep_account_alive(&ms.account).unwrap();
        service.keep_alive(IntegrationId::Google).unwrap();
        let reqs_after_daily = server.requests.lock().unwrap().len();
        assert_eq!(
            reqs_after_daily - reqs_start,
            4,
            "daily boundary must perform exactly 1 MS refresh (token + /me + /org) and 1 Google refresh (token)"
        );

        // A subsequent check within the next 24h must perform 0 additional refreshes.
        service.keep_account_alive(&ms.account).unwrap();
        service.keep_alive(IntegrationId::Google).unwrap();
        assert_eq!(
            server.requests.lock().unwrap().len(),
            reqs_after_daily,
            "second keep-alive check after daily refresh must send 0 requests"
        );
    });

    // 2b-healthy. MS healthy 2-route daily sync (exact same 2 readable routes as baseline).
    let opt_ms_sync_healthy_1x = measure(&mut || {
        let sync = service
            .sync_account(&ms.account, now - Delta::days(1), now + Delta::days(30))
            .unwrap();
        assert_eq!(sync.outcome, AccountSyncOutcome::Available);
        assert_eq!(sync.event_count, 240);
    });

    // Reconfigure MS account to include `denied-cal` (outside measurement) for the
    // denied-route 24h comparison.
    let ms = service
        .configure_calendars(
            &ms.account,
            ms.generation,
            ms.selection_generation,
            &[
                CalendarTarget::Own {
                    calendar_id: "own-cal".into(),
                },
                CalendarTarget::RecipientShared {
                    calendar_id: "shared-cal".into(),
                },
                CalendarTarget::RecipientShared {
                    calendar_id: "denied-cal".into(),
                },
            ],
        )
        .unwrap();

    // 2b-denied. MS daily sync w/ denied route (1x/day because Denied route does NOT enter
    // the hourly retry loop!).
    let opt_ms_sync_denied_24h = measure(&mut || {
        let sync = service
            .sync_account(&ms.account, now - Delta::days(1), now + Delta::days(30))
            .unwrap();
        assert_eq!(sync.outcome, AccountSyncOutcome::Partial);
        assert_eq!(sync.event_count, 240);
    });

    // 2c. MS groups (server-filtered), /me/people ($select), and 2x 120x120 thumbnail photos.
    let users_for_photo = service
        .account_directory(&ms.account, "Mira")
        .unwrap()
        .people;
    let opt_ms_groups_dir_photos = measure(&mut || {
        service.list_calendars(&ms.account).unwrap();
        // Switch to PeopleRead to measure /me/people with $select.
        let mut people_cfg = cfg.clone();
        people_cfg
            .integration
            .get_mut("microsoft-graph")
            .unwrap()
            .directory = GraphDirectory::PeopleRead;
        // Direct backend check on PeopleRead search (same client/token) + thumbnail photos.
        let backend = crate::backend::Backend {
            id: IntegrationId::MicrosoftGraph,
            settings: &people_cfg.settings(IntegrationId::MicrosoftGraph),
            endpoints: &server.endpoints(),
            http: &http,
        };
        assert_eq!(backend.directory(&jwt, "Colleague").unwrap().len(), 10);
        for (idx, person) in users_for_photo.iter().take(2).enumerate() {
            service
                .cache_account_photo(
                    &ms.account,
                    ms.generation,
                    &format!("p-bench{idx}"),
                    person,
                    &|_| true,
                )
                .unwrap()
                .unwrap();
        }
    });

    // 2d. Google sync + unchanged re-sync (hits 304!) + narrowed Google People directory.
    let mut opt_google_resync_304_rx = 0usize;
    let mut opt_google_first_rx = 0usize;
    let opt_google_24h = measure(&mut || {
        let (_, rx0) = server.wire_bytes();
        let first = service
            .sync_calendar(
                IntegrationId::Google,
                now - Delta::days(1),
                now + Delta::days(30),
            )
            .unwrap();
        assert_eq!(first.events.len(), 50);
        let (_, rx_before) = server.wire_bytes();
        opt_google_first_rx = rx_before - rx0;
        let t2 = now + Delta::minutes(25);
        let second = service
            .sync_calendar(
                IntegrationId::Google,
                t2 - Delta::days(1),
                t2 + Delta::days(30),
            )
            .unwrap();
        assert_eq!(second.events.len(), 50);
        let (_, rx_after) = server.wire_bytes();
        opt_google_resync_304_rx = rx_after - rx_before;
        let people = service
            .directory(IntegrationId::Google, "Colleague")
            .unwrap();
        assert_eq!(people.len(), 10);
    });

    let baseline_healthy_total = base_idle_keep_alive
        + base_ms_sync_healthy_1x
        + base_ms_groups_dir_photos
        + base_google_24h;
    let opt_healthy_total =
        opt_idle_keep_alive + opt_ms_sync_healthy_1x + opt_ms_groups_dir_photos + opt_google_24h;
    let opt_denied_total =
        opt_idle_keep_alive + opt_ms_sync_denied_24h + opt_ms_groups_dir_photos + opt_google_24h;
    let idle_keep_alive_pct =
        ((base_idle_keep_alive - opt_idle_keep_alive) as f64 / base_idle_keep_alive as f64) * 100.0;
    let healthy_reduction_pct = ((baseline_healthy_total - opt_healthy_total) as f64
        / baseline_healthy_total as f64)
        * 100.0;
    let total_reduction_pct =
        ((baseline_total - opt_denied_total) as f64 / baseline_total as f64) * 100.0;
    let ms_sync_reduction_pct =
        ((base_ms_sync_24h - opt_ms_sync_denied_24h) as f64 / base_ms_sync_24h as f64) * 100.0;
    let ms_single_sync_pct = ((base_ms_sync_healthy_1x - opt_ms_sync_healthy_1x) as f64
        / base_ms_sync_healthy_1x as f64)
        * 100.0;
    let groups_dir_photos_pct = ((base_ms_groups_dir_photos - opt_ms_groups_dir_photos) as f64
        / base_ms_groups_dir_photos as f64)
        * 100.0;
    let google_reduction_pct =
        ((base_google_24h - opt_google_24h) as f64 / base_google_24h as f64) * 100.0;
    let google_304_rx_pct = ((opt_google_first_rx - opt_google_resync_304_rx) as f64
        / opt_google_first_rx as f64)
        * 100.0;

    eprintln!(
        "\n=== NBR Integrations 24h HTTP Wire Benchmark ===\n\
         Idle keep-alive (24h):        {base_idle_keep_alive:>9} B -> {opt_idle_keep_alive:>9} B (-{idle_keep_alive_pct:.1}%)\n\
         MS single sync (healthy):     {base_ms_sync_healthy_1x:>9} B -> {opt_ms_sync_healthy_1x:>9} B (-{ms_single_sync_pct:.1}%)\n\
         MS sync w/ denied route (24h):{base_ms_sync_24h:>9} B -> {opt_ms_sync_denied_24h:>9} B (-{ms_sync_reduction_pct:.1}%)\n\
         MS groups + dir + 2 photos:   {base_ms_groups_dir_photos:>9} B -> {opt_ms_groups_dir_photos:>9} B (-{groups_dir_photos_pct:.1}%)\n\
         Google sync+resync+dir (24h): {base_google_24h:>9} B -> {opt_google_24h:>9} B (-{google_reduction_pct:.1}%)\n\
         Google 304 re-sync RX:        {opt_google_first_rx:>9} B -> {opt_google_resync_304_rx:>9} B (-{google_304_rx_pct:.1}%)\n\
         TOTAL 24h (healthy accounts): {baseline_healthy_total:>9} B -> {opt_healthy_total:>9} B (-{healthy_reduction_pct:.1}%)\n\
         TOTAL 24h (w/ denied route):  {baseline_total:>9} B -> {opt_denied_total:>9} B (-{total_reduction_pct:.1}%)\n"
    );

    assert!(
        opt_idle_keep_alive > 0,
        "24h benchmark must measure the 1 real daily refresh per provider"
    );
    assert!(
        idle_keep_alive_pct >= 95.0,
        "expected >=95% idle keep-alive wire reduction, got {idle_keep_alive_pct:.1}%"
    );
    assert!(
        google_304_rx_pct >= 99.0,
        "expected >=99% Google 304 RX reduction, got {google_304_rx_pct:.1}%"
    );
    assert!(
        healthy_reduction_pct >= 65.0,
        "expected >=65% healthy 24h wire reduction, got {healthy_reduction_pct:.1}%"
    );
    assert!(
        ms_sync_reduction_pct >= 95.0,
        "expected >=95% MS denied-route sync reduction, got {ms_sync_reduction_pct:.1}%"
    );
    assert!(
        groups_dir_photos_pct >= 80.0,
        "expected >=80% MS groups+dir+photos reduction, got {groups_dir_photos_pct:.1}%"
    );
    assert!(
        google_reduction_pct >= 50.0,
        "expected >=50% Google sync+resync+dir reduction, got {google_reduction_pct:.1}%"
    );
    assert!(
        total_reduction_pct >= 90.0,
        "expected >=90% 24h reduction with denied route, got {total_reduction_pct:.1}%"
    );
}
