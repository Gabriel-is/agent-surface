# The local API

`running.json` in the app's folder has the port. `clients.json` has the tokens. Both are private to the user.

Send `Authorization: Bearer <token>` with every request except `/hello`. A request with an `Origin` header is refused.

| Request | Answer |
| --- | --- |
| `GET /manifest` | the app's name, version, commands and events |
| `POST /do` | runs a command: `{"command": "add", "args": {"by": 2}, "dry_run": false, "wait_ms": 5000}` |
| `GET /result?ticket=7&wait_ms=25000` | the answer to a call that was still waiting |
| `GET /events?since=12&wait_ms=25000` | what happened after event 12 |
| `GET /hello?nonce=<64 hex>` | `{"proof": SHA-256(secret + nonce)}`, to check it's the app before sending a token |

A wait is never longer than 25 seconds; ask again. When one client has more than 8 requests waiting, the next ones are answered at once.

## Answers to `/do` and `/result`

- `{"ok": true, "result": ...}`
- `{"ok": false, "code": "waiting", "ticket": 7, "for_user": true, "message": ...}`: ask `/result`; don't send the command again.
- `{"ok": false, "code": ..., "message": ...}`

| Code | Meaning |
| --- | --- |
| `unknown_command`, `invalid_args`, `no_dry_run` | the call doesn't fit the manifest |
| `not_allowed` | this client may not run commands of that level |
| `user_only` | only the person can do it |
| `declined`, `expired` | the person said no, or didn't answer in 5 minutes |
| `too_many_questions`, `busy` | wait for the earlier ones |
| `unknown_ticket` | there is nothing under it: wrong, too old, or from before the app restarted |
| `failed` | something broke in the app; look at the state before trying again |

An app adds its own codes. An answer can be read again for 10 minutes, as long as the client gets no more than 32 newer ones.

These all come with HTTP status 200. A problem with the request itself has another status:

| Status | Code | Meaning |
| --- | --- | --- |
| 400, 408, 413, 431 | `bad_request` | not readable, too slow or too long |
| 401 | `no_token` | the token isn't allowed (any more) |
| 403 | `not_local` | it came from a web page, or was meant for another host |
| 404 | `not_found` | there is nothing at that address |
| 503 | `no_clients`, `closed` | `clients.json` can't be read, or the app stopped taking calls |

## Events

`{"events": [{"seq": 13, "event": "added", "data": ...}], "next": 13, "missed": false}`. Pass `next` as `since`. `missed` means some were dropped, or the app restarted: read the state again.
