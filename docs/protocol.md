# Messenger web protocol

Observed on `www.facebook.com/messages/` on 2026-12-29, on the owner's own account.
Only names, types and constants are recorded: no cookies, tokens, ids or message text.
Facebook changes this without notice; `version_id` and every `doc_id` rotate.

## 1. Bootstrap

`GET https://www.facebook.com/messages/` with the session cookies returns HTML with
`<script type="application/json">` blocks holding:

| Config | Fields used |
|---|---|
| `CurrentUserInitialData` | `USER_ID`, `NAME`, `APP_ID` |
| `DTSGInitialData`, `LSD` | `token` (GraphQL form fields `fb_dtsg`, `lsd`) |
| `MqttWebDeviceID` | `clientID` (gateway `x-dgw-deviceid`) |
| `DGWWebConfig` | `appId`, `appVersion`, `authType`, `dgwVersion`, `endpoint`, `fbId` |
| `MessengerWebInitData` | `cryptoAuthToken.encrypted_serialized_cat`, `.expiration_time_in_seconds` |

The inbox itself is preloaded by `LSPlatformGraphQLLightspeedRequestQuery`, at
`…__bbox.result.data.viewer.lightspeed_web_request.payload`: a JSON string `{name, step}`
containing a Lightspeed program (section 3).

## 2. Gateway socket

`wss://gateway.facebook.com/ws/lightspeed`, cookie authenticated, query:

| Parameter | Value |
|---|---|
| `x-dgw-appid` | `2220391788200892` |
| `x-dgw-appversion` | `0` |
| `x-dgw-authtype` | `1:0` |
| `x-dgw-version` | `5` |
| `x-dgw-uuid` | user id |
| `x-dgw-tier` | `prod` |
| `x-dgw-deviceid` | `MqttWebDeviceID.clientID` |
| `x-dgw-regionhint` | from the `setRegionHint` procedure (optional) |

One WebSocket message may carry several frames. Integers are little endian.

| Type | Layout | Meaning |
|---|---|---|
| `0x09`, `0x0a` | type only | ping, pong |
| `0x0f` | type, stream `u16`, length `u24`, JSON | open stream (`{}`); reply `{"code":200}` |
| `0x0d` | type, stream `u16`, length `u24`, ack `u16`, JSON | data; length includes the ack field; ack bit `0x8000` asks for an acknowledgement |
| `0x0c` | type, stream `u16`, length `u24` = 2, ack `u16` | acknowledgement |
| `0x0e` | type, stream `u16` | end of stream, sent by both sides |

Request: `{app_id, payload: "<json>", request_id, type}`
Response: `{request_id, payload: "<json {name, step}>", sp: [procedure names], target}`;
pushes have `request_id: null` and arrive on the stream of their sync database.

- **type 2, sync**: `{database, epoch_id, failure_count, last_applied_cursor, sync_params, version}`.
  Databases seen: 1, 2, 16, 95. The stream stays open and receives pushes.
- **type 3, tasks**: `{epoch_id, tasks: [{failure_count, label, payload: "<json>", queue_name, task_id}], version_id}`.
  One stream per request, closed after the response.

| Label | Task | Payload | Queue |
|---|---|---|---|
| 21 | mark read | `thread_id, last_read_watermark_ts, sync_group` | thread key |
| 29 | send reaction | `thread_key, timestamp_ms, message_id, actor_id, reaction, reaction_style, sync_group, send_attribution` (empty `reaction` removes) | `["reaction","<message_id>"]` |
| 46 | send message | `thread_id, otid, source, send_type, sync_group, mark_thread_read, text, initiating_source, skip_url_preview_gen, text_has_links, multitab_env, metadata_dataclass` (`send_type: 3` with `attachment_fbids` for media) | thread key |
| 228 | older messages | `thread_key, direction: 0, reference_timestamp_ms, reference_message_id, sync_group: 1, cursor` | `mrq.<thread>` |

Label 46 was read from the page's code, not observed: no message was sent while recording.

## 3. Lightspeed programs

`step` is a nested array. Element 0 of each array is an opcode:

| Opcode | Meaning |
|---|---|
| 1 | block |
| 5 | call procedure: `[5, "name", args…]` |
| 9 | undefined |
| 19 | 64-bit integer: `[19, "123"]` |

Argument positions used by RustMess:

| Procedure | Arguments |
|---|---|
| `deleteThenInsertThread`, `updateOrInsertThread` | 0 last activity, 1 last read, 2 snippet, 3 name, 4 picture, 7 thread key, 9 thread type |
| `verifyContactRowExists` | 0 id, 2 picture, 3 name |
| `deleteThenInsertContact` | 0 id, 2 picture, 9 name |
| `addParticipantIdToGroupThread` | 0 thread key, 1 contact id, 2 read watermark ms, 4 delivered watermark ms, 5 nickname |
| `updateReadReceipt` | 0 read watermark ms, 1 thread key, 2 contact id |
| `updateDeliveryReceipt` | 0 delivered watermark ms, 1 thread key, 2 contact id |
| `upsertMessage` | 0 text, 3 thread key, 5 timestamp, 8 message id, 9 otid, 10 sender id, 12 is admin, 17 is unsent, 28 reply text |
| `insertBlobAttachment` | 0 filename, 3 playable url, 8 preview url, 14 width, 15 height, 27 thread key, 29 type, 32 message id |
| `insertNewMessageRange` | 0 thread key, 1 min timestamp, 3 min message id, 7 has more before |
| `upsertReaction` | 0 thread key, 2 message id, 3 actor, 4 reaction |
| `executeFirstBlockForSyncTransaction…` (also `…V4`) | 0 database, 3 current cursor |

Thread types: 2 group, 15 encrypted one-to-one, 201 other one-to-one.

## 4. End-to-end encrypted chats

Most personal chats (22 of the 25 listed while recording). The gateway only carries
their metadata: name, picture, activity time. Content travels separately:

- `https://reg-e2ee.facebook.com/v2/fb_register_v2` registers a device, authorised by
  the `cryptoAuthToken` from section 1.
- `wss://web-chat-e2ee.facebook.com/ws/chat` carries messages:
  `Noise_XX_25519_AESGCM_SHA256`, WhatsApp binary nodes, Signal sessions, and
  `WAMsgTransport` / `ConsumerApplication` / `ArmadilloApplication` protobufs.
- History comes from an encrypted backup ("Labyrinth"), unlocked with the user's PIN.
  RustMess reads this one only; sending needs the two connections above.

### Keys

The user types the PIN on Messenger's own page. Facebook checks it there (OPAQUE, limited
attempts), restores the backup and leaves the keys in the page's database:

- `secure_encrypted_backups_client_state`: `deviceId`, `mailboxRootKeyBlob`,
  `ocmfClientStateBlob`
- `secure_encrypted_backups_epochs`: `epochId`, `epochAnonIdBlob`, `epochRootKeyBlob`
- `authorityLevel` 80 marks confirmed rows.

### History request

`POST https://www.facebook.com/api/graphql/`, form encoded, with `fb_dtsg`
(`DTSGInitialData`) and `lsd` (`LSD`) from the page.
Query `EBMessageRangeQueryForThreadsQuery`, `doc_id` 29068454356151597. See `query` in
`src/backup.rs` for the variables. Threads are named by the **other person's id**, not by
the thread key, and `source` is -1.

The answer has `messages_from_selected_threads[].encrypted_messages[]`: `otid`,
`attachment_data[]`, and `protobuf_stanzas` with `top_level_protobuf` (the message) and
`supplemental_protobufs` (reactions, edits, removals).

### Decryption

1. `key = HKDF-SHA256(epoch root key, salt = person id, info = "message_key_in_epoch_" + epoch anon id)`.
   Versions 2 to 4 append `_cipher_version_<n>`; 3 and 4 also `_thread_<person id>` and use
   a zero salt. Only the first form was seen (120 of 120 messages).
2. The first 28 bytes are the nonce: `subkey = HChaCha20(key, nonce[0..16])`, then
   AES-256-GCM with `nonce[16..28]` and additional data `message_thread_<person id>`.
3. The plaintext is a 4-byte big-endian length, the content, and padding.

The content is a `BackupMessage`: 1.1 sender id, 1.2 message id, 2 `MessageApplication`
(1.4.2 `ConsumerApplication`, 1.4.7 `Armadillo`, 2.10 quoted message).

### Pictures

`attachment_cdn_url` is only a path; the host is its `_nc_ht` parameter plus `.fbcdn.net`.
80 bytes of HKDF-SHA256(media key, zero salt, `WhatsApp Image Keys`) give the IV (16),
AES-256-CBC key (32) and HMAC key (32). The file ends with 10 bytes of HMAC-SHA256 over
IV and ciphertext.

## 5. Sending to encrypted chats

Sending needs a device of its own on the account; the backup keys above only read.
Everything here is in `src/e2ee.rs`. Its tests compare against bytes from the page's own
encoders. The page's `MessengerWebInitData.cryptoAuthToken.encrypted_serialized_cat` (CAT,
valid about 14 days) proves the Facebook session to these servers.

### Registration

`POST https://reg-e2ee.facebook.com/v2/fb_register_v2`, form encoded, without cookies:
`fbid`, `fb_cat`, `app_id` (`CurrentUserInitialData.APP_ID`), `device_id` (a new UUID), `e_regid`,
`e_keytype` (5), `e_ident`, `e_skey_id`, `e_skey_val`, `e_skey_sig`, `debug_info`. Binary
values are base64. The answer has `status` 200 and the device number in `wa_device_id`.

### Chat socket

`wss://web-chat-e2ee.facebook.com/ws/chat` speaks WhatsApp's protocol: the header `WA 06 03`,
frames with a 3-byte length, a `Noise_XX_25519_AESGCM_SHA256` handshake and binary stanzas.
The handshake carries a `ClientPayload` with product 1 (Messenger), platform 32, the device
number and the CAT. The server answers `success` or `failure reason=…`: 401 and 415 mean the
device is gone, 413, 414 and 418 a bad CAT.
Addresses are `<user id>:<device>@msgr`, encoded as token 246.

### Sending a text

1. `iq xmlns="fbid:devices"` lists the devices of both people with their identity keys.
2. `iq xmlns="encrypt"` with `key/user` gives keys for devices without a Signal session.
3. The text is a `ConsumerApplication` in a `MessageApplication` in a `MessageTransport`.
   Each device gets its own Signal copy; the user's own devices also get the chat's address.
4. `message` carries the copies and `franking_tag`, the HMAC-SHA256 of the
   `MessageApplication` under the random `frankingKey` inside it.
5. The server confirms with `ack class="message"`; `error` marks a refusal.

RustMess does not write to the backup. The page queues every message it stores, so the
user's other devices should add the copies they receive from RustMess; not seen live yet. The page
also uploads what it sends itself (`WMIMinosPublisher`).

Removing a device: `iq type="set" xmlns="fbid:devices"` with `remove id` and `identity`.
RustMess does not use it.

### Reactions and read receipts

- **Reactions:** encoded as `ConsumerApplication` `ReactionMessage` (`[1, 4, 2, 1, 1, 1, 16]` with
  field 1 `MessageKey { 1: remoteJID, 2: fromMe, 3: ID }`, field 2 `text` — empty string removes —
  and field 4 `senderTimestampMS`). Sent as `<message type="reaction">` with `<meta decrypt-fail="hide"/>`
  and `decrypt-fail="hide"` on each `<enc>` node.
- **Read receipts:** incoming `<receipt type="read" from="<peer>@msgr" t="<unix seconds>">`
  stanzas advance that peer's `read_ms` watermark locally for the matching one-to-one thread.

### Media uploads (regular and E2EE)

- **Regular chats (Mercury):** `POST https://www.facebook.com/ajax/mercury/upload.php?__user=...&__a=1&fb_dtsg=...&lsd=...`
  with `multipart/form-data` containing `farr` (file bytes, filename, content type) and, for voice clips,
  `voice_clip=true` plus `voice_clip_waveform_data` (`{amplitudes, sampling_freq}`).
  The response `payload.metadata` (array for images/audio/files, `{"0": ...}` object for videos) returns the
  attachment ID sent via Lightspeed task label `46` with `send_type: 3` and `attachment_fbids: [id, ...]`.
- **E2EE chats:**
  1. Encrypt plaintext with a random 32-byte `media_key` via HKDF-SHA256 (`WhatsApp Image Keys` /
     `WhatsApp Video Keys` / `WhatsApp Audio Keys` / `WhatsApp Document Keys`), AES-256-CBC PKCS7,
     and 10-byte HMAC-SHA256 over `iv || ciphertext`.
  2. Query upload host and token with `iq type="set" xmlns="w:m"` `<media_conn/>`.
  3. `POST https://<host>/wa-msgr/mms/<image|video|ptt|document>/<b64url(sha256(enc))>?auth=<auth>&token=...`
     returning `direct_path` and `object_id`.
  4. Send `<message type="media">` with `<enc v="3" type="pkmsg|msg" mediatype="...">` wrapping
     `ImageTransport` (`[1, 1, 2]`), `VideoTransport` (`[1, 1, 9]`), `AudioTransport` (`[1, 1, 8]`, `PTT=1`),
     or `DocumentTransport` (`[1, 1, 7]`).
