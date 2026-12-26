<# 02 - API Design

The API is a versioned REST API (`/api/v1/...`). WebSockets will be integrated in
a future phase for real-time live editing.

All endpoints require a valid JWT in the `Authorization: Bearer <token>` header,
except the public ones (`/health`, `/auth/register`, `/auth/login`, `/auth/refresh`,
`GET /images/:hash` and everything under `/public/`). Responses use standard HTTP status codes and a consistent
JSON error envelope.

Every authenticated request also checks the account in the database: a token of a deleted account gets `401`,
a token of an account an admin disabled gets `401` with code `ACCOUNT_DISABLED` (see [Admin](#admin)).

---

## Conventions

### Naming

- Plural nouns for resource collections: `/recipes`, `/tags`, `/users`.
- Singular sub-resources via `:id`: `/recipes/:id`.
- Actions that don't map to CRUD use a verb suffix: `/auth/login`, `/auth/refresh`, `/recipes/:id/copy`.
- Nested ownership is expressed through URL nesting only where the parent is needed for scoping (e.g. `/recipes/:id/ratings`). Globally unique resources stay at the top level.

### Pagination

List endpoints that can grow unbounded (like recipes) use **offset-based pagination** via URL query parameters:

```
?page=1&limit=20
```

| Parameter | Type             | Default | Description                                                        |
|-----------|------------------|---------|--------------------------------------------------------------------|
| `page`    | `integer`        | `1`     | The page number to fetch (1-indexed). Server clamps to `1..=10000`. |
| `limit`   | `integer`        | `20`    | Max items per page. Server clamps to `1..=100`.                    |

Values outside those ranges are clamped rather than rejected, so an
out-of-range page yields an empty list instead of an error. Because the offset
is `(page - 1) * limit`, the page ceiling keeps deep-OFFSET scans bounded and
prevents integer overflow in the offset computation.

Response wrapper:

```json
{
  "data": [ ... ],
  "cursor": "2"   // The next page number as a string, or null when no more pages
}
```

The recipe list/search responses additionally carry `"total"` (see `POST /recipes/search`);
other paginated lists omit it.

Small, bounded catalogs (`/tags`, `/ingredients`) are not paginated but still use the
`{"data": [...]}` envelope (`CatalogResponse<T>`), without a `cursor` field.

### Error Envelope

All error responses use:

```json
{
  "error": {
    "code": "NOT_FOUND",
    "message": "Recipe with id 42 does not exist."
  }
}
```

Standard status codes used: `400` (validation), `401` (unauthenticated), `403` (forbidden), `404` (not found), `409` (conflict), `422` (unprocessable), `500` (internal).

### Timestamps

All timestamps are ISO 8601 UTC strings using the `+00:00` offset form
(`"2026-01-15T14:30:00+00:00"`).

### Conditional GET (ETag)

The responses the frontend caches offline carry an `ETag` and `Cache-Control: private, no-cache`:
`GET /users/me`, `GET /users/me/units`, `GET /tags`, `GET /ingredients` and `GET /categories` (Foodly-FE #624).
The tag is the SHA-256 of the response body (strong, `"<hex>"`, as `/ingredients` has had since #530), i.e. of what **this** user receives for **this** URL (query string
included); it changes exactly when that response changes. Sending it back as `If-None-Match` gets
`304 Not Modified` with the same `ETag` and **no body** while nothing changed, otherwise `200` with the new
tag. Comparison is weak (`W/` ignored), a list of tags and `*` are accepted. Only `200` responses get a tag.
CORS allows the `If-None-Match` request header and exposes `ETag`.

Recipes use `syncVersion` and `GET /recipes/sync-state` instead (see Recipes).

---

## Health

### `GET /api/v1/health`

Unauthenticated, not rate limited. Used by the Docker healthcheck and for monitoring. Checks one pooled
database connection with `SELECT 1` (3 s timeout).

**Response `200 OK`:** `{ "status": "ok", "commit": "<sha>", "version": "<version>" }`

**Response `503 Service Unavailable`:** `{ "status": "db_unavailable", "commit": "<sha>", "version": "<version>" }` — the database is unreachable.

`commit` is the full git SHA the image was built from (Docker build arg `FOODLY_COMMIT`, set by
`deploy/auto-update.sh`), or `unknown` when none was given (e.g. `cargo run`, a plain `docker build`).

`version` is the release version from `Cargo.toml` (`CARGO_PKG_VERSION`, baked in at compile time), in both
responses. Releases and the version scheme: Foodly-FE decision 0008, `CHANGELOG.md`.

---

## Authentication & Account

### `POST /api/v1/auth/register`

Create a new user account. Who may register depends on `REGISTRATION_MODE`:

| Mode | Behaviour |
|------|-----------|
| `invite` (default) | `inviteCode` required; it must exist and be unused. On success the code is marked used in the same transaction as the account is created (of two concurrent registrations with one code exactly one succeeds). |
| `open` | Anyone; `inviteCode` is ignored. |
| `closed` | Always `403 REGISTRATION_CLOSED`. |

Codes are 10 characters from `A-Z2-9` without `I`/`O`, single use, created with the `invite` binary
(`invite create [--count N] [--note TEXT]`, `invite list`). The server trims and upper-cases the code.

**Request:**
```json
{
  "name": "Kolja",
  "email": "kolja@example.com",
  "password": "password123",
  "inviteCode": "K7M2QX9PAB"
}
```

**Response `201 Created`:**
```json
{
  "user": {
    "id": 1,
    "name": "Kolja",
    "email": "kolja@example.com",
    "profilePicture": null
  },
  "accessToken": "eyJ...",
  "refreshToken": "dGhpcyBpcyBhIHJlZnJlc2g..."
}
```

Every new account starts with one ordinary, empty category `Favoriten` (`order` 0, `color` `#e11d48`), created in
the same transaction. It can be renamed or deleted like any other category and is not recreated. Migration
`008_default_favorites.sql` gave it once to every existing user who had no category at that point.

**Errors:**
- `403 Forbidden` with `code: "INVITE_INVALID"` — `invite` mode and the code is missing, unknown or already used.
- `403 Forbidden` with `code: "REGISTRATION_CLOSED"` — `closed` mode.
- `403 Forbidden` with `code: "EMAIL_RESERVED"` — the email is in `ADMIN_EMAILS` (see [Admin](#admin)).
- `409 Conflict` — email already registered.
- `422 Unprocessable` — validation failure (missing fields, weak password, name longer than 60 characters,
  invalid email or longer than 254 characters, etc.).

---

### `POST /api/v1/auth/login`

Authenticate with credentials and receive a JWT token pair.

**Request:**
```json
{
  "email": "kolja@example.com",
  "password": "password123"
}
```

**Response `200 OK`:**
```json
{
  "user": {
    "id": 1,
    "name": "Kolja",
    "email": "kolja@example.com",
    "profilePicture": null
  },
  "accessToken": "eyJ...",
  "refreshToken": "dGhpcyBpcyBhIHJlZnJlc2g..."
}
```

**Errors:**
- `401 Unauthorized` — invalid email or password; code `ACCOUNT_DISABLED` when the password is right but an admin disabled the account.

---

### `POST /api/v1/auth/refresh`

Exchange a valid refresh token for a new access/refresh token pair.

**Request:**
```json
{
  "refreshToken": "dGhpcyBpcyBhIHJlZnJlc2g..."
}
```

**Response `200 OK`:**
```json
{
  "accessToken": "eyJ...(new)...",
  "refreshToken": "ZnJlc2gtcmVmcmVzaA..."
}
```

Every login/register starts a **token family**; each refresh marks the presented token as used and
issues its successor in the same family. A family lives at most **90 days** from the login (no
token is issued beyond that), after which a new login is required. Used tokens stay stored until
the family expires so that a replay can be recognised: if a used token comes back **more than 10 s**
after it was used, the whole family is revoked (also its newest token) and the call gets `401`.
Within 10 s (two tabs refreshing at once) the replay only gets `401`.

**Errors:**
- `401 Unauthorized` — refresh token unknown, expired, already used, or its family revoked or older
  than 90 days.

---

### `POST /api/v1/auth/logout`

Revoke a refresh token and its whole family (the session it belongs to; a used token of the family
works too). Requires authentication (Bearer access token).

**Request:**
```json
{
  "refreshToken": "dGhpcyBpcyBhIHJlZnJlc2g..."
}
```

**Response:** `204 No Content`

---

### `DELETE /api/v1/auth/sessions`

Revoke **all** refresh tokens for the authenticated user. Requires authentication.

**Response:** `204 No Content`

---

### `POST /api/v1/auth/password`

Change the password of the authenticated user. Requires authentication (Bearer access token).

**Request:**
```json
{
  "currentPassword": "password123",
  "newPassword": "new-password456"
}
```

**Response `200 OK`:** a new session, same shape as [`login`](#post-apiv1authlogin) (`user`, `accessToken`,
`refreshToken`).

In one transaction the new password is stored (argon2id) and **all** refresh tokens of the user are deleted,
including the caller's, so every other device is signed out (their access tokens run out as usual); the caller
continues with the returned token pair. A refresh that is in progress at that moment cannot keep a session alive:
the change waits for it and then deletes its successor as well. (A login that checked the old password in the same moment can still
complete; that window is milliseconds wide.) Of two concurrent changes with the same current
password only the first succeeds, the second gets `403 PASSWORD_INVALID`.

Rate limited **per user** with the login budget (`RATE_LIMIT_PER_SECOND`/`RATE_LIMIT_BURST_SIZE`, default burst 5,
then one every 12 s; off with `RATE_LIMIT_MODE=disabled`), so a stolen access token cannot be used to guess the
current password.

**Errors:**
- `403 Forbidden` with `code: "PASSWORD_INVALID"` — `currentPassword` is wrong. Nothing is changed. (403, as for the
  email change, so clients do not mistake it for an expired token and refresh or sign out.)
- `401 Unauthorized` with `code: "UNAUTHORIZED"` — missing or invalid access token.
- `422 Unprocessable` — `newPassword` shorter than 8 characters or equal to `currentPassword`.
- `429 TOO_MANY_REQUESTS` — rate limit.

---

## Current User

### `GET /api/v1/users/me`

Return the authenticated user's own profile. Used by the frontend `CatalogProvider` on startup to identify the current user.

**Response `200 OK`:**
```json
{
  "id": 1,
  "name": "Kolja",
  "email": "kolja@example.com",
  "profilePicture": "a3f8c2...",
  "isAdmin": false
}
```

`isAdmin` is `true` when the user's current email is in `ADMIN_EMAILS` (see [Admin](#admin)). Only this endpoint
carries it; login and profile updates return the user without it.

---

### `PATCH /api/v1/users/me`

Update the authenticated user's profile fields. Only provided fields are updated.

**Request:**
```json
{
  "name": "Kolja M.",
  "email": "kolja.m@example.com",
  "currentPassword": "password123",
  "refreshToken": "dGhpcyBpcyBhIHJlZnJlc2g..."
}
```

Name and email are trimmed. `name`: 1–60 characters. `email`: at most 254 characters and of the
form `local@domain.tld`.

**Changing the email** (any textual change of the stored value) requires `currentPassword`. On
success every refresh token of the user is revoked except the session (token family) of
`refreshToken`, the caller's own current token, if sent; without it all sessions end. `currentPassword` and `refreshToken` are ignored when the
email stays the same.

`PATCH` and `PUT /users/me` together are rate limited per user (burst 5, then one every 30 s;
`429 TOO_MANY_REQUESTS`), so the password check cannot be used to guess passwords.

**Response `200 OK`:** *(returns the full updated user object, same shape as `GET /users/me`)*

**Errors:**
- `403 PASSWORD_REQUIRED` — email changes but `currentPassword` is missing.
- `403 EMAIL_RESERVED` — the new email is in `ADMIN_EMAILS`; only an admin can assign it (see [Admin](#admin)).
- `403 PASSWORD_INVALID` — `currentPassword` is wrong.
- `422 Unprocessable` — name empty or longer than 60 characters, email invalid or too long.

---

### `PUT /api/v1/users/me`

Full replacement of the authenticated user's profile core fields. Unlike `PATCH`,
both `name` and `email` are **required** — omitting either one fails body
deserialization rather than silently keeping the old value.

**Request:**
```json
{
  "name": "Kolja M.",
  "email": "kolja@example.com",
  "currentPassword": "password123",
  "refreshToken": "dGhpcyBpcyBhIHJlZnJlc2g..."
}
```

Same rules as `PATCH`: `currentPassword` is required only if `email` differs from the stored one,
and then other sessions are revoked.

**Response `200 OK`:** *(returns the full updated user object, same shape as `GET /users/me`)*

**Errors:**
- `403 PASSWORD_REQUIRED` / `403 PASSWORD_INVALID` — see `PATCH`.
- `422 Unprocessable` — `name` or `email` empty, too long or (email) invalid.

---

### `PUT /api/v1/users/me/profile-picture`

Upload or replace the user's profile picture. Body is the raw image binary (`Content-Type: image/jpeg`, `image/png`, or `image/webp`). Only JPEG, PNG and WEBP are accepted, detected from the magic bytes (the request header is ignored); SVG, HTML and anything else is `422`.

The upload is also registered in the `images` table (`owner_id` = the user), so the picture is retrievable through `GET /api/v1/images/:hash` as well.
It counts against the storage quota (the bytes of a previous picture that will be deleted count as free, so a swap
works at the quota) and is rate limited like `POST /images`. The previous picture (image row and file)
is deleted unless it is still in use: another user's profile picture, a recipe image, or an image someone else owns or
uploaded too. A previous picture kept only because someone else uploaded it too is then removed by the orphan
cleanup once the grace period has passed (see `POST /api/v1/images`).

**Response `200 OK`:**
```json
{
  "profilePicture": "b7e2d1..."
}
```

**Errors:**
- `413 QUOTA_EXCEEDED` — storage quota exceeded (see `POST /images`).
- `422 Unprocessable Entity` — empty body, or unsupported format.
- `429 TOO_MANY_REQUESTS` — upload rate limit.

---

### `DELETE /api/v1/users/me/profile-picture`

Remove the user's profile picture. The image is deleted under the same rules as when it is replaced.

**Response `204 No Content`**

---

### `GET /api/v1/users/me/units`

All distinct, non-blank ingredient `unit` values from recipes the caller **owns** (shared recipes do not count),
trimmed and sorted case-insensitively. Case is kept; only exact duplicates are removed.

**Response `200 OK`:**
```json
{ "data": ["EL", "g", "Prise"] }
```

---

## User Search (for invitations)

### `GET /api/v1/users/search`

Search for users by name (or partial name) for use in "invite to recipe" or "add to group" dropdowns. Returns a compact list of matching users. **Does not return the full user object** — only the fields needed for the dropdown display.

**Query parameters:**

| Parameter | Type      | Required | Description                                                                                  |
|-----------|-----------|----------|----------------------------------------------------------------------------------------------|
| `q`       | `string`  | yes      | Search query (min 1 char). Matches against user `name` (case-insensitive, prefix/substring). |
| `limit`   | `integer` | no       | Max results (default `10`, server cap `50`).                                                 |

**Response `200 OK`:**
```json
{
  "data": [
    { "id": 2, "name": "Mara", "profilePicture": null },
    { "id": 3, "name": "Jonas", "profilePicture": "c4f1..." }
  ]
}
```

> The authenticated user (the one performing the search) is **excluded** from results — you don't invite yourself.

**Errors:**
- `400 Bad Request` — the `q` query parameter is missing entirely. Rejected by the axum `Query` extractor *before* the handler runs, so the body is the extractor's own message (`Failed to deserialize query string: missing field q`), not the usual error envelope.
- `422 Unprocessable` — `q` is present but empty (`?q=`); the handler rejects it with `"q cannot be empty"`.

---

## Bulk User Lookup

### `GET /api/v1/users?ids=2,3,5`

Resolve a set of user ids to compact display data in a single request. The frontend uses this to render `owner`, `editors`, `viewers`, and `rating[].user` names from the id references returned by the recipe endpoints (replaces the client-side `listUsers` mock).

**Query parameters:**

| Parameter | Type     | Required | Description                                                        |
|-----------|----------|----------|--------------------------------------------------------------------|
| `ids`     | `string` | yes      | Comma-separated user ids, e.g. `2,3,5`. Whitespace around ids is ignored. |

Malformed segments are **dropped silently** (`ids=1,abc,3` → `[1, 3]`). A missing or empty `ids` parameter returns an empty list rather than an error.

**Bounds:** at most **100** ids per request, and the raw `ids` parameter may not
exceed **2048 bytes** (`422 Unprocessable` beyond either limit — the byte cap
keeps the split/parse work bounded).

**Response `200 OK`:**
```json
{
  "data": [
    { "id": 2, "name": "Mara", "profilePicture": "c4f1..." },
    { "id": 3, "name": "Jonas", "profilePicture": null }
  ]
}
```

> Same compact shape as `GET /users/search` — `id`, `name`, `profilePicture` only. Email addresses are **never** included. Unknown ids are omitted from the result. Order is not guaranteed.

**Errors:**
- `401 Unauthorized` — missing/invalid access token.
- `422 Unprocessable` — more than 100 ids, or an `ids` parameter longer than 2048 bytes.

---

## Recipes

### `GET /api/v1/recipes`

Fetch a paginated list of all recipes accessible to the authenticated user. This is a fast, highly-cacheable endpoint designed for the initial catalog load. It internally uses the same logic as the search endpoint but accepts only pagination parameters in the query string.

**Query parameters:**
- `page` (integer, default: 1, max: 10_000)
- `limit` (integer, default: 20, max: 100)

**Response `200 OK`:** *(Returns the same paginated `RecipePreview` list structure as `POST /api/v1/recipes/search`)*

---

### `POST /api/v1/recipes/search`

Search and list recipes accessible to the authenticated user (owned + shared as editor/viewer). Allows filtering by tags, categories, ingredients, max work time, access rights, and share states. Also supports dynamic sorting (e.g. by rating, name, total time) and uses offset-based pagination. Returns **preview data** — a subset of fields optimized for the list view. Sections, ingredients, steps, and notes are **not** included. If the request body is omitted or empty (`{}`), it behaves identically to a fetch-all endpoint.

**Query parameters:**
- `page` (integer, default: 1, max: 10_000)
- `limit` (integer, default: 20, max: 100)

**Request:**
```json
{
  "filters": {
    "categories": [1, 2],
    "tags": ["Hauptgericht", "Vegan"],
    "ingredients": [5],
    "maxWorkTime": 30,
    "accessRights": ["owner", "editor", "viewer"],
    "shareStates": ["private", "shared", "collaborative"],
    "group": 4
  },
  "sort": {
    "field": "rating", // "name", "workTime" | "work_time", "totalTime" | "total_time", "rating", "accessSince", "createdAt" | "created_at", "updatedAt" | "updated_at"
    "order": "desc"    // "asc", "desc"
  }
}
```
*(All fields are optional. Filters use strict AND logic where arrays are provided. The ID/string filter arrays (`categories`, `tags`, `ingredients`) accept at most **100** entries; the enum filter arrays (`accessRights`, `shareStates`) accept at most **10** entries (duplicates are deduped and there are only three variants each). `accessRights` matches the user's **effective role** (`myRole`): a direct viewer who is editor through a group counts as `editor` only. `shareStates` counts direct, group and category shares, the latter with the role they pass on: `shared` = has viewers or viewer groups, `collaborative` = has editors or editor groups, `private` = own recipe with neither. `categories` takes the user's own categories and those shared with them; any other id matches nothing. Requests exceeding a cap are rejected with `422 Unprocessable` (`"categories accepts at most 100 entries"`, `"accessRights accepts at most 10 entries"`, etc.). `group` (a group id) keeps only recipes **shared with that group** (as editor or viewer group, see [`PUT /recipes/:id/groups`](#put-apiv1recipesidgroups), or through a category shared with it); recipes shared with every person of the group one by one do not count, and a group of just its owner does not list all of the owner's recipes. *(This replaces decision F1 a, "shared with every person of the group", Foodly-FE #598.)* It combines with all other filters and sorts, and `total` counts with it. A group the requesting user cannot see (neither owner nor member, or unknown) is rejected with `404 Not Found`. Sort fields are case-sensitive; the snake_case spellings `work_time`, `total_time`, `created_at` and `updated_at` are accepted as aliases of `workTime`, `totalTime`, `createdAt` and `updatedAt`. Every sort ends with `id ASC` as tie-breaker, so paging never repeats or skips a recipe. `rating` sorts by the average of all ratings (quarter steps count); recipes without a rating come last in **both** directions.)*

**Response `200 OK`:**
```json
{
  "data": [
    {
      "id": 1,
      "owner": 1,
      "editors": [2],
      "viewers": [3],
      "editorGroups": [4],
      "viewerGroups": [],
      "name": "Spaghetti Bolognese",
      "tags": ["Hauptgericht", "Italienisch"],
      "source": "https://example.com/bolognese",
      "rating": [{ "user": 1, "rating": 5.0 }, { "user": 3, "rating": 4.25 }],
      "time": "45 min",
      "workMinutes": 20,
      "overallMinutes": 45,
      "sizeNumber": 4,
      "sizeText": "{Portionen}",
      "sizeNote": "1 {Auflaufform} (30×20 cm)",
      "mainImage": { "id": 1, "hash": "a3f8c2d1e5...", "name": null },
      "createdAt": "2026-01-10T12:00:00+00:00",
      "updatedAt": "2026-03-15T09:30:00+00:00",
      "syncVersion": 7,
      "myAccessSince": "2026-02-01T08:15:00+00:00",
      "myRole": "owner"
    }
  ],
  "cursor": "2",
  "total": 42
}
```

> **Scope:** The backend **only returns recipes where the user is `owner`, `editor`, or `viewer`**, directly, through a group the recipe is shared with or through a [shared category](#shared-categories). The frontend does not need to filter by access itself. The `cursor` in the response represents the next page number as a string, or `null` if there are no more pages. `total` is the number of matches across all pages with the same filters (independent of `page`/`limit`; `limit=1` is a cheap way to count). `GET /recipes` returns it too.

> **`myRole`:** the *requesting* user's effective role, `"owner"`, `"editor"` or `"viewer"`: the highest over ownership, the direct lists, every group the recipe is shared with that the user currently belongs to (as owner or member of the group), and every [shared category](#shared-categories). The frontend uses it instead of deriving the role itself.

> **`myAccessSince`:** when the *requesting* user gained access to the recipe, the **earliest** over all their access paths: for the `owner` it equals `createdAt`; for a direct editor/viewer it is the share's `added_at`; through a group it is the later of the group share's `added_at` and the user joining the group (the group owner counts from the share); through a category it is the latest of the share, joining the group and the recipe being added. Use it for "recently shared with you" ordering; `sort.field = "accessSince"` orders by the same value.

> **`categoryShare`** (preview and detail, Foodly-FE #870): the highest role, `"editor"` or `"viewer"`, that [shared categories](#shared-categories) pass on for this recipe, to anyone; `null` when none passes it on. The same for every user, and it never names the category.

> **`syncVersion`** (preview and detail, Foodly-FE #624): a counter that grows with **every** change visible in `GET /recipes/:id` for any user: content (`PUT`, incl. tags, sections, ingredients, steps, nutrition, source, images and main image), ratings of any user (set and delete), editors and viewers (set, leave via `members/me`), group shares, everything that can change `categoryShare` (it may also grow when the value stays the same), ownership transfer, and the shared rows the detail shows by reference (catalog name of a linked ingredient, image name). It can grow by more than one per request; compare for equality only. It does **not** change for per-user data outside the detail (personal notes, comments, categories that are not shared, the order within a category, public links) nor for `myRole`/`myAccessSince` (see `GET /recipes/sync-state`). `updatedAt` stays the content timestamp: ratings and shares do not move it, so the conflict check (`baseUpdatedAt`) is unaffected. Existing recipes start at 1.

**Errors:**
- `400 Bad Request` — malformed query string (`page` / `limit` not integers), or a request body that is not valid JSON syntax. Both are rejected by the axum extractors before the handler runs.
- `415 Unsupported Media Type` — a body was sent without `Content-Type: application/json`.
- `401 Unauthorized` — missing/invalid access token.
- `404 Not Found` — `filters.group` names a group the user is neither owner nor member of.
- `422 Unprocessable` — a filter array exceeds its cap (see above), a body field has the wrong type, or `sort.field` is not a known field. The sort error message lists the accepted spellings and repeats the rejected value, e.g. `sort.field must be one of name, workTime, work_time, totalTime, total_time, rating, accessSince, createdAt, created_at, updatedAt, updated_at (got "worktime")`. Unknown sort fields are rejected rather than silently falling back to ordering by id.

---

### `GET /api/v1/recipes/:id`

Get a single recipe with **full data** including sections, ingredients, steps, notes, and images.

**Response `200 OK`:**
```json
{
  "id": 1,
  "owner": 1,
  "editors": [2],
  "viewers": [3],
  "editorGroups": [4],
  "viewerGroups": [],
  "name": "Spaghetti Bolognese",
  "tags": ["Hauptgericht", "Italienisch"],
  "source": "https://example.com/bolognese",
  "rating": [{ "user": 1, "rating": 5.0 }, { "user": 3, "rating": 4.25 }],
  "time": "45 min",
  "workMinutes": 20,
  "overallMinutes": 45,
  "sizeNumber": 4,
  "sizeText": "{Portionen}",
  "sizeNote": "1 {Auflaufform} (30×20 cm)",
  "notes": ["Am besten mit frischem Basilikum servieren."],
  "mainImage": { "id": 1, "hash": "a3f8c2d1e5...", "name": null },
  "images": [
    { "id": 2, "hash": "b2e4f6a8c1...", "name": null },
    { "id": 3, "hash": "c3d5e7f9b2...", "name": null }
  ],
  "sections": [
    {
      "id": 1,
      "name": null,
      "ingredients": [
        {
          "id": 1,
          "ingredient": { "id": 1, "name": "Spaghetti" },
          "text": null,
          "amount": "500",
          "amountPrefix": null,
          "unit": "g",
          "displayName": null
        },
        {
          "id": 2,
          "ingredient": { "id": 7, "name": "Weizenmehl Type 405" },
          "text": null,
          "amount": "200",
          "amountPrefix": null,
          "unit": "g",
          "displayName": "Mehl"
        },
        {
          "id": 3,
          "ingredient": null,
          "text": "etwas Petersilie zum Garnieren",
          "amount": null,
          "amountPrefix": null,
          "unit": null,
          "displayName": null
        }
      ],
      "steps": [
        "Nudeln in Salzwasser kochen.",
        "Hackfleisch anbraten."
      ]
    }
  ],
  "nutrition": { "kcal": 650, "fat": 22, "carbs": 80, "protein": 30, "salt": 2.1 },
  "createdAt": "2026-01-10T12:00:00+00:00",
  "updatedAt": "2026-03-15T09:30:00+00:00",
  "syncVersion": 7,
  "myAccessSince": "2026-01-10T12:00:00+00:00",
  "myRole": "owner"
}
```

> `rating` lists every user's rating (preview and detail), ordered by user id. `nutrition` (per serving) is only part
> of the detail, `null` when the recipe has none.

**Errors:**
- `404 Not Found` — recipe does not exist.
- `403 Forbidden` — user has no role on the recipe (directly or through a group).

> `myAccessSince` and `myRole` follow the same semantics as in the previews. `editorGroups`/`viewerGroups` (detail and previews, sorted by id) are the groups the recipe is shared with; they can include groups the caller is not part of.

---

### `GET /api/v1/recipes/sync-state`

Compact state of **every** recipe the user can read (owner, direct, group or category share; the same access rule as
everywhere else), ordered by `id`, **not paginated**. For the frontend's delta sync (Foodly-FE #624): it reloads
`GET /recipes/:id` only for entries where any of the three values differs from its cache, and drops cached
recipes that are missing here (deleted, or access revoked).

**Response `200 OK`:**
```json
{ "data": [ { "id": 12, "syncVersion": 7, "myRole": "editor", "myAccessSince": "2026-12-01T10:00:00+00:00" } ] }
```

> `myRole` and `myAccessSince` are per user and can change without a new `syncVersion`, e.g. when the user joins
> or leaves a group the recipe is shared with, or a category is shared with them. Same semantics as in the previews. No further fields.

**Errors:** `401 Unauthorized`.

---

### `POST /api/v1/recipes`

Create a new recipe. The authenticated user becomes the `owner`.

**Request:**
```json
{
  "name": "Neues Rezept",
  "tags": ["Hauptgericht"],
  "source": null,
  "time": null,
  "workMinutes": null,
  "overallMinutes": null,
  "sizeNumber": 4,
  "sizeText": "{Portionen}",
  "sizeNote": "1 {Auflaufform} (30×20 cm)",
  "notes": [],
  "mainImage": null,
  "images": [],
  "sections": [
    {
      "name": null,
      "ingredients": [
        {
          "ingredient": 1,
          "text": null,
          "amount": "200",
          "amountPrefix": null,
          "unit": "g",
          "displayName": null
        }
      ],
      "steps": ["Schritt 1"]
    }
  ]
}
```

> `nutrition` is optional: `{ "kcal", "fat", "carbs", "protein", "sugar"?, "saturatedFat"?, "fiber"?, "salt"? }` or `null`. All values
> are numbers `>= 0`, otherwise `422`; unknown keys are dropped. On create a missing field means none.

> Note: In the create/update request, `ingredient` is just the `IngredientId` (a number) or `null`. The server expands it to `{ id, name }` in responses.

> **Ingredient spelling and auto-linking** (create, update and copy with a body; Foodly-FE #607):
> - `displayName` (optional, missing or blank = `null`) is the spelling a linked line was entered with, e.g. `"Mehl"`
>   for `"Weizenmehl Type 405"`. It must be an **alias of that line's ingredient** (any case) and is stored in the
>   catalog's spelling (`"mEHL"` → `"Mehl"`). The ingredient's name or plural is accepted and stored as `null` (the
>   catalog name and the FE's plural rule apply). Anything else, and any `displayName` on a free-text line
>   (`ingredient: null`), is `422` with `code: "INVALID_DISPLAY_NAME"`. Clients that do not send it store `null`.
> - A **free-text line** whose whole `text` (trimmed, any case) is the name, plural or alias of **exactly one** catalog
>   entry is linked to it: `ingredient` = that entry, `text` = `null`, `displayName` = the alias (catalog spelling) or
>   `null` for a name/plural. `amount`, `amountPrefix` and `unit` stay. Text matching several entries, or only part of
>   one (`"Mehl, gesiebt"`), stays free text. The response shows the linked lines; existing recipes are linked on
>   their next save.
> - If the catalog later drops the alias or the entry, `displayName` falls back to `null` (and `ingredient` to `null`
>   for a removed entry).

> The same id → object expansion applies to images: requests send `mainImage` / `images`
> as image ids (or `null` / `[]`), while responses return full `ImageRef` objects
> `{ id, hash, name }` (`mainImage` is `null` when unset).

> A recipe may only reference images the caller owns or has uploaded (re-uploading identical bytes
> counts), plus — on `PUT` — images already attached to this recipe, so an editor keeps the owner's photos.
> `POST /recipes/:id/copy` and `POST /recipes/from-public-link` may reuse the source recipe's images (the copy keeps referencing them, so their owner
> cannot delete them while the copy exists). Anything else, including unknown ids, is
> `422` with a message naming the field (`mainImage: …` / `images[2]: …`).

**Response `200 OK`:** *(full recipe object, same shape as `GET /recipes/:id`)*

**Errors:**
- `422 Unprocessable` — validation failure (empty name, image the caller may not use, etc.).
- `422 Unprocessable` with `code: "INVALID_DISPLAY_NAME"` — a `displayName` that is not an alias of its line's
  ingredient, or one on a free-text line (see above; also for `PUT` and copy with a body).

> **Field limits** (create and update, `422` with a message naming the field): `name` at most 200
> characters; `source`, `time`, `sizeText`, `sizeNote`, every `notes` entry, section `name`, every step and every
> ingredient `text`/`amount`/`amountPrefix`/`unit`/`displayName` at most 10 000 characters; at most 100 steps and
> 200 ingredients summed across all sections; at most 100 sections, 100 notes and 100 tags of at most
> 200 characters each.

> **Size** (create, update and copy with a body, Foodly-FE #634): `sizeNumber` is a number with up to two decimals
> (`2.5` servings); more decimals are rounded half away from zero (`2.555` → `2.56`). Allowed is what stays
> between `0.01` and `9999.99` after rounding, anything else (`0`, `-1`, `0.004`, `10000`) is `422`. Responses
> write whole values as integers (`4`) and fractions as decimals (`2.5`), never as strings. `sizeNote` is the
> reference size or form shown next to the servings (`"1 {Auflaufform} (30×20 cm)"`), TagText like `sizeText`,
> display only and never scaled. It is also accepted without `sizeNumber` (no `422`, the FE ignores it then).
> A missing `sizeNote` counts as `null`, so a `PUT` without it clears it. Copy without a body takes both over.

> **Free tags** (create, update and copy): unknown tags are created, there is no `POST /tags`. Each entry is
> normalized first (trimmed, inner whitespace collapsed to one space, one leading `#` removed) and matched
> **case-insensitively**: `" meal  prep"`, `"#Meal Prep"` and `"MEAL PREP"` all store the existing id
> `"Meal prep"` in its existing spelling. A **new** tag is created in its canonical spelling (below), so the spelling
> no longer depends on who saved first; a curated tag (with an icon) keeps the admin's name. Spellings of the same
> tag within one payload collapse to one entry. An entry that matches an existing tag as sent (case-insensitively) keeps
> that tag even if it is not in normalized form (a curated tag such as `"BBQ  & Grill"`; since 029 every other tag is canonical). `422` for an entry that is empty after normalizing, or a new tag
> longer than **40** characters (existing longer tags stay usable).

> **Canonical tag spelling** (Foodly-FE #714, „Satzanfang groß, Rest klein“; `canonical_tag_name` in
> `src/services/validation.rs`, the FE applies the same rule offline, #700):
> 1. Normalize as above.
> 2. Everything lowercase.
> 3. The first letter that starts a word part (not right after a letter or digit) uppercase, unless its capital is
>    more than one character (`ß`).
>
> There is **no exception for abbreviations** (owner decision on #714): `BBQ` → `Bbq`, `REIS` → `Reis`. Tags in
> capitals exist only as curated tags (with an icon), which keep the admin's name.
>
> | Input | Canonical | Input | Canonical |
> |---|---|---|---|
> | `vegan`, `VEGAN`, ` Vegan ` | `Vegan` | `ÄPFEL`, `äpfel` | `Äpfel` |
> | `low carb`, `Low Carb`, `LOW CARB` | `Low carb` | `SÜSS` | `Süss` |
> | `bbq`, `BBQ` | `Bbq` | `BBQ sauce` | `Bbq sauce` |
> | `REIS` | `Reis` | `LOW-CARB` | `Low-carb` |
> | `schnell & einfach` | `Schnell & einfach` | `5MIN` | `5min` |
> | `5 minuten` | `5 Minuten` | `#meal  PREP` | `Meal prep` |
> | `(vegan)` | `(Vegan)` | `süß` | `Süß` |
>
> An existing tag is matched case-insensitively and keeps its spelling; a save never renames a tag. Migration 029
> renamed every existing tag without an icon to its canonical spelling once (see `04_Database_Layout.md`), so after it
> every tag is canonical or curated.

> **Tag variants** (Foodly-FE #763, #695): a tag is a name plus an optional icon, its id is `name` or `name~icon`
> (`"Vegan~fluent:1f331"`). `tags` takes ids; each entry is resolved like this:
> 1. An entry that is an **existing id** (case-insensitively) keeps that id as is, even one with a `~` from before #763.
> 2. Otherwise it is split at the first `~` into name and icon ref. Normalizing, canonical spelling and the 40-character
>    limit apply to the **name only**; the ref is kept unchanged.
> 3. An existing variant with the same name (case-insensitively) and the same icon is used.
> 4. Otherwise a new variant is created. Its name takes the exact spelling of an existing variant with the same name,
>    otherwise the canonical spelling: `vegan~fluent:1f331` with an existing `Vegan` → `Vegan~fluent:1f331`,
>    `#vegan~fluent:1f331` → `Vegan~fluent:1f331`, `123~lucide:leaf` stays.
>
> `422` for a new variant whose ref does not match `^(lucide|tabler|fluent):[a-z0-9-]{1,64}$`, for an `svg:` ref
> (those exist only from operator icons), and for a `~` in the name (`Foo~bar` and `a~b~lucide:leaf` when they are not
> existing ids). There is no icon catalog in the backend: a ref is only checked syntactically.
>
> **Aliases** (Foodly-FE #764): before step 1, an entry that is the old id of a renamed tag (`tag_aliases`, matched
> normalized and case-insensitively) is replaced by the tag's current id, so old clients, the offline queue and drafts
> cannot bring a renamed tag back: `"Portionen"` stores `"Portionen~svg:<hash>"` after migration 032, no new
> `Portionen` is created. Since 032 no id contains a `~` other than the icon separator.

> **Tag tokens in texts** (create, update and copy, Foodly-FE #762): the FE renders `{Tag}` and `{!Tag}` in TagText
> fields as tag chips and matches the id exactly. A save therefore rewrites every token whose name matches **exactly
> one** existing tag (normalized and case-insensitive as above) to that tag's id: `{eigene  kreation}` →
> `{Eigene kreation}`, `{!WIP}` → `{!Wip}`. The `!` stays; unknown tokens (`{Gibtsnicht}`), braces without a tag and all
> text outside the braces stay unchanged. Tags the same save creates count. Fields: `name`, `time`, `sizeText`,
> `sizeNote`, each of `notes`, and per section `name`, `steps`, and per ingredient `text`, `amount`, `amountPrefix`,
> `unit`, `displayName`; the response shows the rewritten texts. Personal notes (`PUT /notes/me`) are rewritten the same
> way. Migration 030 rewrote the stored texts once (see `04_Database_Layout.md`). Token syntax as in the FE:
> `\{(!?)([^{}]+)\}`; the function is `rewrite_tag_tokens` in `src/services/tag_tokens.rs`. Old ids of renamed tags
> (`tag_aliases`, #764) are rewritten to the new id: `{Portionen}` → `{Portionen~svg:<hash>}`; an alias wins over a tag
> with the same key (normalized, case-insensitive id). Migration 032 rewrote the stored texts with the aliases once more.

---

### `PUT /api/v1/recipes/:id`

Full update of a recipe. Replaces the entire recipe content. Requires `owner` or `editor` role.

**Request:** *(same shape as `POST /recipes`, all fields required — except `nutrition`: if the field is missing the
stored value stays, `null` clears it.)* Plus an optional field:

| Field           | Type                  | Notes                                                                                   |
|-----------------|-----------------------|-----------------------------------------------------------------------------------------|
| `baseUpdatedAt` | `string` (RFC 3339)   | The recipe's `updatedAt` as the client last received it. If set and the recipe has been changed since, the update is rejected with `409 STALE_RECIPE` and nothing is written. Compared as a timestamp (any offset, microsecond precision), so the `updatedAt` from a response sent back unchanged always matches. If absent, the last write wins (older clients). Ignored by `POST /recipes` and `POST /recipes/:id/copy`. |

**Response `200 OK`:** *(full recipe object, with the new `updatedAt`)*

**Errors:**
- `400 Bad Request` — `baseUpdatedAt` is not an RFC 3339 timestamp string (code `BAD_REQUEST`; `null` counts as absent).
- `403 Forbidden` — user is viewer or has no access.
- `404 Not Found` — recipe does not exist.
- `409 Conflict` — code `STALE_RECIPE`: `baseUpdatedAt` differs from the recipe's current `updatedAt` (someone
  saved in between). Checked after 403/404, under a row lock, so of two concurrent saves with the same base only
  one succeeds. The client should reload the recipe and let the user redo or merge the change.
- `422 Unprocessable` — validation failure (empty name, negative `nutrition` value, an image the caller may not
  use — see `POST /recipes`, etc.).

---

### `DELETE /api/v1/recipes/:id`

Delete a recipe. Requires `owner` role.

**Response `204 No Content`**

**Errors:**
- `403 Forbidden` — user is not owner.
- `404 Not Found` — recipe does not exist.

---

### `POST /api/v1/recipes/:id/copy`

Create a personal copy of a recipe. The authenticated user becomes the owner of the copy; `editors` and `viewers` are empty on the new copy; ratings, personal notes (`/notes/me`) and category assignments are not copied. Requires at least `viewer` access on the source recipe.

**Request:** one of
- *(empty body, with or without `Content-Type`)* — copies the source 1:1 (incl. `nutrition`, images and each line's
  `displayName`; free-text lines are not auto-linked) and appends ` (Copy)` to the name.
- *(same shape as `POST /recipes`)* — creates the recipe from the body as is (name without suffix), e.g. the
  source edited in the client before saving. Validation, field limits, `displayName` and auto-linking as for
  `POST /recipes`; the body may
  reuse the source recipe's images, any other foreign image is `422`.

**Response `200 OK`:** *(full recipe object of the new copy)*

**Errors:**
- `400 Bad Request` — body is not valid JSON.
- `403 Forbidden` — no read access to the source recipe (checked before the body).
- `404 Not Found` — source recipe does not exist.
- `422 Unprocessable` — body fails validation (missing or empty name, image the caller may not use, etc.).

### `POST /api/v1/recipes/from-public-link`

Saves a publicly shared recipe as the caller's own (Foodly-FE #869). The link stands in for read access: the caller gets
the copy and no access to the original.

**Request:** `{ "recipeToken": "q5Yv…" }`, the token of a [public link](#public-recipe-links), or
`{ "categoryToken": "q5Yv…", "recipeId": 12 }` for a recipe a [public link to a category](#public-category-links) shows.

The copy has the content [`GET /public/recipes/:token`](#get-apiv1publicrecipestoken) shows, under exactly the same name
(no ` (Copy)`): sections, ingredients with their catalog link and `displayName`, tags, nutrition, images, source, notes.
Shares, ratings, comments and personal notes are not copied. The original stays unchanged. The copy references the same
images, so they stay when the original is deleted.
As with every save, `{…}` tag tokens in texts take the spelling of the stored tag.

**Response `200 OK`:** *(full recipe object of the new copy, as for `POST /recipes/:id/copy`)*

**Errors:**
- `401 Unauthorized` — not signed in.
- `404 Not Found` — unknown token (also after the recipe or category was deleted), or the category's link does not show
  this recipe.
- `410 Gone` — code `LINK_GONE`: the link was revoked or has expired.
- `422 Unprocessable` — neither of the two forms, both at once, or a wrong type.

---

## Recipe Sharing

Managing who can view/edit a recipe. A recipe is shared with users directly (`editors`, `viewers`) and with groups (`editorGroups`, `viewerGroups`, one role per group). A group share gives its role to every **current** person of the group, the group owner included: someone joining the group has access at once, someone leaving or removed from it loses it, unless they still have access directly or through another group. Where several paths meet, the highest role counts (owner > editor > viewer, exposed as `myRole`). Deleting a group drops only its shares.

**Who may share (Foodly-FE #599).** Viewing cannot be protected (copies and screenshots always work), so sharing rights only decide **who maintains the recipe's share lists**; changing the recipe stays with owner and editors. The rights follow the caller's **effective** role (`myRole`, also when it comes through a group):

- **Owner:** everything; only the owner deletes the recipe and transfers ownership ([`PUT /owner`](#put-apiv1recipesidowner)).
- **Editor:** maintains the lists fully: adds and removes people and groups, changes their roles, appoints editors. The owner is in no list and cannot be affected.
- **Viewer:** may only add **viewers**, as people or groups. With the replace semantics of the `PUT` lists: the new `viewers` must contain all current viewers (same for `viewers` in `PUT /groups`), `editors` (and `editors` in `PUT /groups`) must stay exactly as they are; putting a current editor into the viewers is a role change. Anything else is `403`, and nothing is changed. Sending the current lists back unchanged is allowed.

There is no "only I may share" switch, and the recipe has no extra `canManageSharing` field: clients derive the allowed actions from `myRole` with the table below.

| Endpoint | Owner | Editor | Viewer | No access |
| --- | --- | --- | --- | --- |
| `PUT /recipes/:id/editors` | ✓ | ✓ | only unchanged | `403` |
| `PUT /recipes/:id/viewers` | ✓ | ✓ | only adding (superset, no editor) | `403` |
| `PUT /recipes/:id/groups` | ✓ | ✓ | only adding viewer groups (`viewers` superset, `editors` unchanged) | `403` |
| `DELETE /recipes/:id/members/me` | `409` | ✓ direct; `409` if only through a group or category | ✓ direct; `409` if only through a group or category | `404` |
| `GET /recipes/:id/access` | ✓ | ✓ | `403` | `403` |
| `PUT /recipes/:id/owner` | ✓ | `403` | `403` | `403` |
| `DELETE /recipes/:id` | ✓ | `403` | `403` | `403` |

An unknown recipe is `404` on every endpoint.

> **Superseded:** decision F3 a ("only the owner shares") no longer applies (Foodly-FE #599).

Direct editors and viewers can remove **themselves** ([`DELETE /members/me`](#delete-apiv1recipesidmembersme)). The owner can hand the recipe to one of its editors ([`PUT /owner`](#put-apiv1recipesidowner)).

The two user list endpoints (`PUT /editors`, `PUT /viewers`) replace **one** list and return **all** share lists, because the two lists exclude each other: a user put into one list is removed from the other. A user who switches roles keeps their access date (`added_at`, exposed as `myAccessSince`); a user who stays in a list keeps theirs; a newly added user gets the current time. Duplicate ids are collapsed. Sharing does **not** change the recipe's `updatedAt` (it does raise `syncVersion`).

### `PUT /api/v1/recipes/:id/editors`

Set the editor list for a recipe (replaces the current list).

**Request:**
```json
{
  "userIds": [2, 5]
}
```

**Response `200 OK`:** *(all share lists after the change, each sorted by id)*
```json
{
  "editors": [2, 5],
  "viewers": [3],
  "editorGroups": [4],
  "viewerGroups": []
}
```

**Errors:**
- `403 Forbidden` — no access to the recipe, or a viewer changes more than adding viewers (see [Who may share](#recipe-sharing)).
- `404 Not Found` — recipe does not exist.
- `422 Unprocessable` — `userIds` contains the owner, an unknown user id, or more than **100** distinct ids.

---

### `PUT /api/v1/recipes/:id/viewers`

Set the viewer list for a recipe (replaces the current list). Same rules, response and errors as `PUT /editors`.

**Request:**
```json
{
  "userIds": [3, 7]
}
```

**Response `200 OK`:**
```json
{
  "editors": [2],
  "viewers": [3, 7],
  "editorGroups": [4],
  "viewerGroups": []
}
```

---

### `PUT /api/v1/recipes/:id/groups`

Replace the group shares of a recipe (Foodly-FE #598). Both lists are required; a group appears in at most one of them. A group moved between the lists keeps its `added_at`; duplicate ids are collapsed. Same permissions as `PUT /editors`: owner and editors freely, a viewer only adds viewer groups. Allowed are groups the caller can see (owner or member of the group, as `GET /groups/:id`). A group already shared with the recipe is also accepted in its **current** role even if the caller cannot see it (e.g. after leaving it), so a list read back from the recipe can always be sent again; changing its role or adding it back after removal needs visibility. Does not change the recipe's `updatedAt`.

**Request:**
```json
{
  "editors": [4],
  "viewers": [9]
}
```

**Response `200 OK`:** all share lists, as for `PUT /editors`.
```json
{
  "editors": [2],
  "viewers": [3],
  "editorGroups": [4],
  "viewerGroups": [9]
}
```

**Errors:**
- `403 Forbidden` — no access to the recipe, or a viewer removes a group or changes a group's role.
- `404 Not Found` — recipe does not exist.
- `422 Unprocessable` — a field is missing, a group is in both lists, a list has more than **100** distinct ids, or a group does not exist or is not visible to the caller (and not already shared with the recipe in that role).

---

### `DELETE /api/v1/recipes/:id/members/me`

A direct editor or viewer removes themselves from the recipe's share (they were not asked when it was shared). Access through a group is left by leaving the group ([`DELETE /groups/:id/members/me`](#delete-apiv1groupsidmembersme)); a user who still has access through a group after this call keeps it. The same goes for access through a [shared category](#shared-categories), left with [`DELETE /categories/:id/members/me`](#delete-apiv1categoriesidmembersme). Afterwards the recipe no longer shows up for them in `GET /recipes`, `POST /recipes/search` or `GET /recipes/:id` (`403`), exactly as if the owner had removed them. Their personal note, rating and comments on the recipe stay stored, as when the owner removes them: ratings and comments remain visible to the others, the note becomes visible to them again if the recipe is shared with them again. Does not change the recipe's `updatedAt`.

**Response `204 No Content`**

**Errors:**
- `404 Not Found` — recipe does not exist, or the user has no access to it (also when calling it a second time). Unlike other recipe routes, a recipe that exists but is not shared with the user also answers `404`, not `403`.
- `409 Conflict` — user is the owner (an owner can only delete the recipe), or the user is no direct editor/viewer and has access only through a group. With code `ACCESS_VIA_CATEGORY` when it is only through a category.

---

### `GET /api/v1/recipes/:id/access`

The shared categories that pass the recipe on, for its owner and editors (Foodly-FE #871). It names who is behind each one,
not the category: access ends by taking the recipe from the person who added it.

**Response `200 OK`:**
```json
{
  "categories": [{ "ownerId": 3, "addedBy": 7, "role": "viewer", "personCount": 4 }]
}
```

`role` is the highest role the category passes on, `personCount` everyone in it, its owner included, each person once.

**Errors:** `403 Forbidden` for viewers and without access, `404 Not Found` for an unknown recipe.

---

### `PUT /api/v1/recipes/:id/owner`

The owner transfers the recipe to one of its **direct editors** (only users in `editors`; an editor only through a group cannot become owner). In one transaction:

- `owner` becomes the target user, who is removed from `editors`.
- The previous owner becomes an editor with a new access date (`added_at` = now, exposed to them as `myAccessSince`).

Everything else stays as it is: the other editors and viewers (with their access dates), ratings, comments, personal notes, the main image and gallery images (including images uploaded by others; the new owner can save the recipe with them unchanged). Categories are per user: the previous owner keeps their category assignments, the new owner gets none. Does not change the recipe's `updatedAt`.

For the new owner `myAccessSince` follows the owner rule (equals `createdAt`), so their former editor access date is not kept.

**Request:**
```json
{
  "userId": 2
}
```

**Response `200 OK`:** the updated recipe, exactly as [`GET /recipes/:id`](#get-apiv1recipesid) returns it to the caller, who is now an editor.

**Errors:**
- `403 Forbidden` — user is not the owner (also for editors and viewers of the recipe).
- `404 Not Found` — recipe does not exist.
- `422 Unprocessable` — `userId` is the owner themselves, or not a direct editor of the recipe (a viewer, a user without access, or an unknown id).

---

## Public Recipe Links

A recipe can get **public links** (Foodly-FE #515): anyone with the link reads the recipe without an account, read-only, always in its **current** state (no snapshot). The token (32 random bytes, base64url without padding, 43 characters) is stored in clear so an active link can be copied again; it only reads this one recipe and is secured by expiry and revocation.

Owner and editors (effective role `myRole`, also through a group) list, create and revoke links; viewers and users without access get `403`, an unknown recipe `404`. Links belong to the **recipe**, not to the person who created them: a link stays valid when its creator loses access, until someone revokes it or it expires. Everyone allowed sees every active link with its creator and may revoke any of them. Deleting the recipe deletes its links.

`PublicLink`:
```json
{
  "id": 7,
  "token": "q5Yv0cVbJ7m6mZ3xg9K0Q3n7bQ1tR8uW2yA4cE6gI8k",
  "createdAt": "2026-12-16T10:00:00+00:00",
  "createdBy": 2,
  "expiresAt": "2026-12-23T10:00:00+00:00"
}
```
`expiresAt` is `null` for a link that never expires; `createdBy` is `null` once the creator's account no longer exists.

### `GET /api/v1/recipes/:id/public-links`

The recipe's **active** links (not revoked, not expired), newest first.

**Response `200 OK`:** `{ "data": PublicLink[], "cursor": null }`

**Errors:** `403` (viewer or no access), `404` (recipe does not exist).

### `POST /api/v1/recipes/:id/public-links`

Creates a link. A recipe has at most **20** active links.

**Request:** `{ "expiresAt": "2026-12-23T10:00:00Z" }`. `expiresAt` absent or `null` means the link never expires; otherwise it must be an RFC 3339 timestamp in the future.

**Response `201 Created`:** the new `PublicLink`.

**Errors:**
- `400 Bad Request` — `expiresAt` is not an RFC 3339 timestamp string, or not in the future.
- `403 Forbidden` — viewer or no access.
- `404 Not Found` — recipe does not exist.
- `409 Conflict` — the recipe already has 20 active links (revoked and expired ones do not count).

### `DELETE /api/v1/recipes/:id/public-links/:linkId`

Revokes a link (sets its `revoked_at`); from then on it answers `410`. Revoking a revoked or expired link again is `204` as well.

**Response `204 No Content`.**

**Errors:** `403` (viewer or no access), `404` (recipe does not exist, or no link with this id on this recipe).

### `GET /api/v1/public/recipes/:token`

**No authentication.** The recipe behind the link as `PublicRecipe`: the recipe content only.

```json
{
  "name": "Ofengemüse",
  "author": { "displayName": "Anna" },
  "tags": ["vegan"],
  "source": "https://example.com/ofengemuese",
  "time": null,
  "workMinutes": 15,
  "overallMinutes": 45,
  "sizeNumber": 2,
  "sizeText": "Portionen",
  "sizeNote": null,
  "notes": ["Schmeckt auch kalt"],
  "mainImage": { "id": 3, "hash": "ab12…", "name": null },
  "images": [],
  "sections": [ { "id": 1, "name": "Gemüse", "ingredients": [ … ], "steps": ["Schneiden", "Backen"] } ],
  "nutrition": null,
  "updatedAt": "2026-12-16T10:00:00+00:00"
}
```

The ingredient lines are those of [`GET /recipes/:id`](#get-apiv1recipesid), but `ingredient` also carries the plural from the catalog, which
needs a login: `{ "id": 12, "name": "Karotte", "plural": "Karotten", "weightPlural": true }`. Both are `null` as in
[`GET /ingredients`](#get-apiv1ingredients) when the catalog has none (Foodly-FE #896).

`notes` are the recipe's own notes (shown under the title, part of the content). **Not included:** the recipe id, owner and any other user id, editors, viewers, groups, ratings, comments, personal notes (`/notes/me`), `myRole`, `myAccessSince`.

Every response of `/api/v1/public/*` (also errors and `429`) carries `X-Robots-Tag: noindex` and `Cache-Control: no-store`. Rate limited per client IP (same key as the auth limits, see `RATE_LIMIT_MODE`): a burst of 30 requests, then one per second (60 per minute sustained); beyond that `429`.

**Errors:**
- `404 Not Found` — unknown token (also after the recipe was deleted).
- `410 Gone` — code `LINK_GONE`: the link was revoked or has expired.
- `429 Too Many Requests` — rate limit.

Images: the public view loads `mainImage`/`images` through [`GET /images/:hash`](#get-apiv1imageshash), which needs no authentication today. If images move behind Bearer auth or signed URLs (Foodly-FE #504), the public view needs an extra `GET /public/recipes/:token/images/:hash` (not built yet).

Reachability: CORS allows `GET` from the configured `CORS_ALLOWED_ORIGINS` (the frontend that renders the public view), and Caddy proxies every path to the backend, so `/api/v1/public/*` needs no extra configuration.

---

## Invite links (Foodly-FE #868)

Whoever accepts an invite link becomes a direct editor or viewer of the recipe. Owner and editors (effective role) manage
the links; viewers get `403`. An invite belongs to the recipe, not to its creator. Not to be confused with the
registration codes under `/admin/invites`. For categories see [Invite links to categories](#invite-links-to-categories).

Removing someone from the recipe does not revoke its invites: whoever knows an active link they never redeemed can still
accept it. To keep a removed person out, revoke the active invites as well.

**`Invite`:**
```json
{
  "id": 4,
  "token": "q5Yv0cVbJ7m6mZ3xg9K0Q3n7bQ1tR8uW2yA4cE6gI8k",
  "role": "editor",
  "createdAt": "2026-12-24T10:00:00+00:00",
  "createdBy": 2,
  "expiresAt": null,
  "maxUses": 5,
  "uses": 1
}
```
`uses` counts the people who got their role through the link; opening the preview does not count.

### `GET /api/v1/recipes/:id/invites`

The recipe's **active** invites (not revoked, not expired), newest first. Used-up invites are included: their
participants can still open them, and they count towards the limit of 20 until they are revoked.

**Response `200 OK`:** `{ "data": Invite[], "cursor": null }`

**Errors:** `403` (viewer or no access), `404` (recipe does not exist).

### `POST /api/v1/recipes/:id/invites`

**Request:** `{ "role": "editor" | "viewer", "expiresAt"?: string | null, "maxUses"?: number | null }`. `expiresAt` as for
public links; `maxUses` is 1 to 100, absent or `null` means no limit. A recipe has at most **20** active invites.

**Response `201 Created`:** the new `Invite`.

**Errors:**
- `400 Bad Request` — `expiresAt` is not an RFC 3339 timestamp string, or not in the future.
- `403 Forbidden` — viewer or no access.
- `404 Not Found` — recipe does not exist.
- `409 Conflict` — the recipe already has 20 active invites.
- `422 Unprocessable Entity` — `role` missing or not `editor`/`viewer`, or `maxUses` not a whole number from 1 to 100.

### `DELETE /api/v1/recipes/:id/invites/:inviteId`

Revokes an invite; from then on it answers `410`. Whoever accepted it keeps their role. Revoking it again is `204` as well.

**Response `204 No Content`.**

**Errors:** `403` (viewer or no access), `404` (recipe does not exist, or no invite with this id on this recipe).

### `GET /api/v1/public/invites/:token`

**No authentication.** What the link leads to. Same headers and rate limit as
[`GET /public/recipes/:token`](#get-apiv1publicrecipestoken).

```json
{
  "kind": "recipe",
  "title": "Ofengemüse",
  "image": { "id": 3, "hash": "ab12…", "name": null },
  "recipeCount": null,
  "color": null,
  "colorLight": null,
  "colorDark": null,
  "role": "editor",
  "inviter": { "displayName": "Anna" },
  "expiresAt": null
}
```

`image` is the recipe's main image or `null`. For a category `kind` is `"category"`, `title` its name, `image` `null` and
`recipeCount` the number of recipes the invited person will see (`null` for a recipe). `color`, `colorLight` and
`colorDark` are those of the category (Foodly-FE #949), all three `null` for a recipe. `inviter` is the
creator, or the owner of the recipe or category once the creator's account no longer exists. No user ids, emails or recipe content.

A used-up invite still answers `200`, because without authentication the server cannot tell whether a participant asks;
accepting it reports `INVITE_USED_UP`.

**Errors:** `404` (unknown token, also after the recipe or category was deleted), `410` (code `LINK_GONE`: revoked or
expired), `429`.

### `POST /api/v1/invites/:token/accept`

Makes the caller a direct editor or viewer of the recipe or category. No request body.

**Response `200 OK`:** `{ "kind": "recipe", "id": 12, "role": "editor", "changed": true }`, for a category with `kind`
`"category"` and its id.

`role` is the caller's effective role afterwards. `changed` is `false` when they already had the same or a higher
effective role (also as owner or through a group): nothing changes and nothing is counted. A viewer becomes an editor
through an editor invite and keeps their `added_at` (`myAccessSince`).

**Errors**, checked in this order (the unchanged `200` comes after `410 LINK_GONE`):
- `404 Not Found` — unknown token.
- `410 Gone` — code `LINK_GONE`: revoked or expired, also for participants.
- `409 Conflict` — code `INVITE_ALREADY_USED`: the caller redeemed this invite before and no longer has its role (left,
  removed or given a lower one). They need a new invite.
- `410 Gone` — code `INVITE_USED_UP`: `maxUses` people have accepted it.
- `409 Conflict` — code `CONFLICT`: the recipe already has 100 editors or viewers, the category 100 people; not counted.

---

## Ratings

Ratings are embedded inside the recipe object on read (`rating[]` in preview and detail). These endpoints manage the current user's own rating on a recipe. Rating does not change the recipe's `updatedAt`.

### `PUT /api/v1/recipes/:id/ratings/me`

Set or update the current user's rating for a recipe. Requires at least `viewer` access.

**Request:**
```json
{
  "rating": 4.25
}
```

> `rating` is a JSON number from 1 to 5 in steps of 0.25 (`1`, `1.25`, … `4.75`, `5`). Whole numbers such as `4` stay
> valid. Anything else (e.g. `4.3`, `0.75`, `5.25`) or a non-number (e.g. the string `"4,25"`) is rejected.

**Response `200 OK`:**
```json
{
  "user": 1,
  "rating": 4.25
}
```

**Errors:**
- `403 Forbidden` — user is not owner/editor/viewer.
- `404 Not Found` — recipe does not exist.
- `400 Bad Request` — body is not valid JSON (this includes a number literal beyond the `f64` range, e.g. `1e400`).
- `422 Unprocessable` — `rating` outside 1–5, not a multiple of 0.25, or not a number.

---

### `DELETE /api/v1/recipes/:id/ratings/me`

Remove the current user's rating from a recipe. Requires at least `viewer` access.

**Response `204 No Content`** — also when the user had no rating.

**Errors:**
- `403 Forbidden` — user is not owner/editor/viewer.
- `404 Not Found` — recipe does not exist.

---

## Recipe Notes

A private note per user and recipe. Needs read access to the recipe (owner, editor or viewer): `404` when the recipe
does not exist, `403` otherwise, as for `GET /recipes/:id`. Writing a note does not change the recipe's `updatedAt`.

### `GET /api/v1/recipes/:id/notes/me`

**Response `200 OK`:**
```json
{ "text": "Mehr Salz", "updatedAt": "2026-12-14T10:00:00+00:00" }
```

Without a note: `{ "text": "", "updatedAt": null }`.

---

### `PUT /api/v1/recipes/:id/notes/me`

**Request:** `{ "text": "Mehr Salz" }`

The text is trimmed, max. 5000 characters (`422`). An empty text deletes the note and answers
`{ "text": "", "updatedAt": null }`.
Tag tokens are stored in the tags' spelling, as for recipe texts (see *Tag tokens in texts* under
`POST /recipes`).

**Response `200 OK`:** same shape as `GET`.

---

## Recipe Comments

Everyone with access to the recipe (owner, editors, viewers) reads and writes comments. The author and the recipe
owner may delete a comment; comments cannot be edited. No access → `403`, unknown recipe → `404`.

### `GET /api/v1/recipes/:id/comments?page=1&limit=20`

Oldest first, paginated like the other lists.

**Response `200 OK`:**
```json
{
  "data": [
    { "id": 12, "user": 3, "text": "Sehr lecker!", "createdAt": "2026-12-14T10:00:00+00:00" }
  ],
  "cursor": null
}
```

---

### `POST /api/v1/recipes/:id/comments`

**Request:** `{ "text": "Sehr lecker!" }` — trimmed, 1–2000 characters (`422`).

**Response `201 Created`:** the comment (shape as above).

---

### `DELETE /api/v1/recipes/:id/comments/:commentId`

**Response `204 No Content`.** `403` unless the caller is the author or the recipe owner; `404` when the comment does
not belong to this recipe.

---

## User Categories

A category belongs to one user, its owner, who can share it with people and groups (Foodly-FE #871). Everyone else gets
`404` for it, participants get `403` for what only the owner may do: name, colors, setting the whole recipe list, shares, transfer,
delete.

### Shared categories

A category is shared with people and groups, as `editor` or `viewer`, at most 100 of each. For the recipes in it
(Foodly-FE #870):

- Everyone in the category (its owner, the people, everyone in the groups) sees the recipe in the **weaker** of two
  roles: their own role in the category, and the role the person who **added** the recipe has on it as owner, through a
  direct or a group share. Owners count as editors, so nobody becomes the owner of a recipe through a category.
- Access through a category is not passed on through another one.
- A recipe stops counting when the person who added it leaves the category, is removed or loses their access to the
  recipe. When they become a viewer of the category, it stays.
- Roles over all paths combine as everywhere: the highest wins (`myRole`), the earliest access counts (`myAccessSince`).

### `GET /api/v1/categories`

List the categories of the authenticated user, ordered by `order`: only their own, or with `include=shared` also those
shared with them. A shared one they have not sorted yet comes last.

**Query parameters:**

| Parameter | Type     | Required | Description                                                        |
|-----------|----------|----------|--------------------------------------------------------------------|
| `page`    | `int`    | no       | 1-based page number (default: `1`).                                |
| `limit`   | `int`    | no       | Page size (default: `20`, max: `100`).                             |
| `include` | `string` | no       | `shared` adds the categories shared with the user, others are `422`. |

**Response `200 OK`:**
```json
{
  "data": [
    {
      "id": 1,
      "user": 1,
      "name": "Favoriten",
      "recipes": [1, 6, 8, 13],
      "order": 0,
      "color": "#e11d48",
      "colorLight": null,
      "colorDark": null,
      "myRole": "owner",
      "shared": true,
      "myRecipes": [1, 6, 8, 13],
      "privateRecipes": [6],
      "hasPublicLink": true
    }
  ],
  "cursor": "2"
}
```

- `recipes`: the user's recipes in the category. Rows that stopped counting (see above) are missing for everyone. The
  owner's list keeps what they added themselves, also when they can no longer read it.
- `myRole`: `owner`, `editor` or `viewer`, the highest over a direct share and groups.
- `shared`: shared with at least one person or group.
- `myRecipes`: of `recipes`, those the user added.
- `privateRecipes`: of `recipes`, those the owner added but cannot pass on, because they see them only through another
  category or not at all any more. Only the owner gets them, for others they are missing in `recipes` and this list is
  empty.
- `hasPublicLink`: the category has an active [public link](#public-category-links). Everyone in it learns that, for
  instance before adding a recipe; the link itself only the owner sees.

> `cursor` is the next `page` number when more data is available, otherwise `null`. Pass it back as `page` to fetch the next page.

---

### `POST /api/v1/categories`

Create a new category.

**Request:**
```json
{
  "name": "Schnelle Küche",
  "color": "#0ea5e9",
  "colorLight": null,
  "colorDark": null
}
```

**Response `200 OK`:** *(full category object; `recipes` starts as `[]`, `order` is auto-assigned)*

`name` and `color` must be non-empty; `name`, `color`, `colorLight` and `colorDark` at most 200
characters (`422` otherwise, also for `PUT`).

---

### `PUT /api/v1/categories/:id`

Update a category's metadata (name, colors). Does **not** change the recipe list — use the recipe-assignment endpoints below.

**Request:**
```json
{
  "name": "Favoriten ⭐",
  "color": "#dc2626",
  "colorLight": "#fecaca",
  "colorDark": "#991b1b"
}
```

**Response `200 OK`:** *(full category object)*

**Errors:**
- `403 Forbidden` — the category is only shared with the user.
- `404 Not Found` — category does not exist or the user has no access to it.

---

### `DELETE /api/v1/categories/:id`

Delete a category. Recipes in it are **not** deleted; they become uncategorized. Everyone it was shared with loses it, and
the access to recipes they had only through it. Only the owner (`403` for participants).

**Response `204 No Content`**

---

### `PUT /api/v1/categories/:id/recipes`

Set order and content of the owner's category as a whole: for sorting, and for older apps. New apps add and remove single
recipes with the endpoints below.

- Recipes the owner added and that are missing in the list are removed.
- Recipes **others** added are never removed: the list may come from an app that does not know them yet. Missing ones go to
  the end.
- Recipes already in the category may be in the list even if the owner has no access to them any more. They keep who added
  them and when.
- If the row of a recipe in the list stopped counting (see [Shared categories](#shared-categories)), it becomes the
  owner's if they can read the recipe, and stays as it is otherwise.

**Bound:** at most **500** recipe IDs per request and 500 recipes in the category (`422 Unprocessable` beyond that). Rows
that do not count at the moment are not part of the 500, so when someone comes back it can be more.

**Request:**
```json
{
  "recipeIds": [1, 8, 6, 13]
}
```

**Response `200 OK`:**
```json
{
  "recipes": [1, 8, 6, 13]
}
```

**Errors:**
- `403 Forbidden` — the category is only shared with the user.
- `404 Not Found` — category does not exist or the user has no access to it.
- `422 Unprocessable` — new recipe IDs that the user doesn't have access to, an ID twice, more than 500 recipe IDs in the
  request, or new ones that would make more than 500 recipes in the category.

---

### `PUT /api/v1/categories/:id/recipes/:recipeId`

Add one recipe at the end, for the owner and editors of the category (Foodly-FE #884). No request body.

- Already in the category: nothing changes, not even who added it.
- Its row stopped counting: it becomes the caller's, at the end and with the current time.
- Only the owner sees it there (`privateRecipes`) and an editor adds it: it becomes the editor's too, so everyone sees it,
  but keeps its place. From then on it leaves the category like every recipe of the editor.

**Response `200 OK`:** *(full category object)*

**Errors:**
- `403 Forbidden` for viewers, `404 Not Found` without access to the category.
- `422 Unprocessable` with code `RECIPE_NOT_SHAREABLE` — an editor has no access to the recipe as its owner, directly or
  through a group. What they see only through a category cannot be passed on.
- `422 Unprocessable` — the owner cannot read the recipe, or the category already has 500 recipes. In their own category
  owners may add every recipe they can read.

---

### `DELETE /api/v1/categories/:id/recipes/:recipeId`

Remove one recipe. The owner removes any, an editor only those they added.

**Response `204 No Content`**, also when the recipe is not in the category.

**Errors:** `403 Forbidden` for viewers and for editors on a recipe someone else added, `404 Not Found` without access to
the category.

---

### `PUT /api/v1/categories/order`

Reorder all categories at once. Expects the full list of category IDs in the desired order, the user's own and those
shared with them. It changes only the order of the user, nobody else's. IDs of other categories are ignored, and a list
with only the user's own categories (older apps) leaves the position of the shared ones as it is.

**Bound:** at most **100** category IDs per request (`422 Unprocessable` beyond that).

**Request:**
```json
{
  "categoryIds": [3, 1, 2, 4]
}
```

**Response `200 OK`:**
```json
{
  "data": [
    { "id": 3, "order": 0 },
    { "id": 1, "order": 1 },
    { "id": 2, "order": 2 },
    { "id": 4, "order": 3 }
  ]
}
```

---

### `GET /api/v1/categories/:id/members`

Who the category is shared with, for everyone in it.

**Response `200 OK`:**
```json
{
  "owner": 1,
  "members": [{ "userId": 2, "role": "editor", "addedAt": "2026-12-24T18:00:00+00:00" }],
  "groups": [{ "groupId": 5, "name": "WG", "role": "viewer", "addedAt": "2026-12-24T18:00:00+00:00" }]
}
```

---

### `PUT /api/v1/categories/:id/members/:userId`, `PUT /api/v1/categories/:id/groups/:groupId`

Share with a person or a group, or change their role, which keeps `addedAt`. Only the owner. Each is set on its own, not as
a list: a list would throw out whoever joined while the dialog was open.

**Request:** `{ "role": "editor" }` or `{ "role": "viewer" }`

**Response `200 OK`:** as `GET /categories/:id/members`.

**Errors:**
- `403 Forbidden` for participants, `404 Not Found` without access.
- `422 Unprocessable` — unknown user, the owner themselves, a group the owner does not see (not owner or member of it),
  or already 100 people or 100 groups. A group already in the category stays when the owner leaves it, but its role can
  no longer be changed.

---

### `DELETE /api/v1/categories/:id/members/:userId`, `DELETE /api/v1/categories/:id/groups/:groupId`

End a share. Only the owner. What the person added stops counting (see [Shared categories](#shared-categories)).

**Response `204 No Content`**, also when the category was not shared with them.

---

### `DELETE /api/v1/categories/:id/members/me`

Leave the category. Someone who is also in it through a group keeps that access.

**Response `204 No Content`**

**Errors:**
- `404 Not Found` — category does not exist or the user has no access to it.
- `409 Conflict` — with code `ACCESS_VIA_GROUP` when the user is in it only through a group: they leave the group
  instead. Without it for the owner, who can only transfer or delete the category.

---

### `PUT /api/v1/categories/:id/owner`

The owner hands the category to one of its **direct editors** (not one through a group) and becomes an editor. All
recipes, who added them and everyone's access stay, also to recipes the new owner sees only through the category. Both keep
the category's position in their list. For the new owner `myAccessSince` can move back to when a recipe was added, as for
every owner. Exception: the previous owner's `privateRecipes` are only visible to an owner who
added them, so they no longer count.

**Request:** `{ "userId": 7 }`

**Response `200 OK`:** the category as the previous owner now sees it.

**Errors:**
- `403 Forbidden` for participants, `404 Not Found` without access.
- `422 Unprocessable` — the target is no direct editor of the category.

---

### Invite links to categories

`GET /api/v1/categories/:id/invites`, `POST /api/v1/categories/:id/invites`,
`DELETE /api/v1/categories/:id/invites/:inviteId` (Foodly-FE #872)

Whoever accepts one becomes a direct editor or viewer of the category. Requests, responses, errors and limits are those of
the [invite links to recipes](#invite-links-foodly-fe-868), preview and accept use the same endpoints. Different is who
manages them: only the category's **owner** (`403` for participants, `404` without access). After a transfer that is the
new owner, and the links stay valid.

---

### Public category links

`GET /api/v1/categories/:id/public-links`, `POST /api/v1/categories/:id/public-links`,
`DELETE /api/v1/categories/:id/public-links/:linkId` (Foodly-FE #872)

Read-only links to a category for people without an account. Like the [public recipe links](#public-recipe-links), but
managed only by the category's **owner** (`403` for participants, `404` without access).

### `GET /api/v1/public/categories/:token`

**No authentication.** Same headers and rate limit as [`GET /public/recipes/:token`](#get-apiv1publicrecipestoken).

```json
{
  "name": "Backen",
  "color": "#0ea5e9",
  "colorLight": null,
  "colorDark": null,
  "owner": { "displayName": "Anna" },
  "recipes": [
    {
      "id": 12,
      "name": "Apfelkuchen",
      "tags": ["vegan"],
      "time": null,
      "workMinutes": 20,
      "overallMinutes": 60,
      "mainImage": { "id": 3, "hash": "ab12…", "name": null }
    }
  ]
}
```

`recipes` are in the order of the category, all at once. Only those are in it whose person who **added** them is owner or
editor of the recipe, directly or through a group: nobody publishes what was only shown to them. When they lose that role
or leave the category, the recipe is gone with the next request. **Not included:** who takes part, user ids, emails.

**Errors:** `404` (unknown token, also after the category was deleted), `410` (code `LINK_GONE`), `429`.

### `GET /api/v1/public/categories/:token/recipes/:recipeId`

**No authentication.** One of the recipes above, as `PublicRecipe` like
[`GET /public/recipes/:token`](#get-apiv1publicrecipestoken).

**Errors:** as above; `404` also for a recipe the list does not show, whether it exists or not.

---

## Groups

Groups are user-curated lists of users that recipes can be shared with ([`PUT /recipes/:id/groups`](#put-apiv1recipesidgroups), Foodly-FE #598). A group has a single `owner` (its creator); `members` never contains the owner. A recipe shared with a group is shared, in the group's role, with every **current** person of the group, the owner included; someone added to the group later sees it at once. The "recipes of a group" are the recipes shared with the group (`filters.group` in [`POST /recipes/search`](#post-apiv1recipessearch)).

> **Superseded:** decision F1 a (13.12.: a group grants no access by itself, sharing via a group adds its people one by one, "recipes of the group" = shared with every person of the group) no longer applies. Existing individual shares stay individual shares.

Owner and members see a group; only the owner changes or deletes it (`403` for members). A member can only leave it ([`DELETE /groups/:id/members/me`](#delete-apiv1groupsidmembersme)). Anyone else gets `404`.

**Leaving a group** (or being removed from it) ends the access its recipe shares gave; access the user has directly or through another group stays.

### `GET /api/v1/groups`

List all groups where the authenticated user is `owner` or `member`, sorted by name (case-insensitive). Not paginated.

**Response `200 OK`:**
```json
{
  "data": [
    {
      "id": 1,
      "name": "Familie",
      "owner": 1,
      "members": [2, 3]
    }
  ]
}
```

---

### `GET /api/v1/groups/:id`

A single group (full group object as above).

**Errors:**
- `404 Not Found` — group does not exist or the user is neither owner nor member.

---

### `POST /api/v1/groups`

Create a new group. The authenticated user becomes the `owner`.

**Request:**
```json
{
  "name": "Familie",
  "members": [2, 3]
}
```

`name` is trimmed and must be 1–60 characters. `members` (optional, default `[]`) must not contain the owner, only known user ids, at most **50** distinct ids; duplicates are collapsed.

**Response `201 Created`:** *(full group object)*

**Errors:**
- `422 Unprocessable` — invalid `name` or `members` (see above).

---

### `PUT /api/v1/groups/:id`

Update a group. Both fields are optional; an absent field stays unchanged, `members` replaces the whole list. Same validation as `POST`. Requires `owner` role.

**Request:**
```json
{
  "name": "Familie & Freunde",
  "members": [2, 3, 5]
}
```

**Response `200 OK`:** *(full group object)*

**Errors:**
- `403 Forbidden` — user is a member, not the owner.
- `404 Not Found` — group does not exist or the user is neither owner nor member.
- `422 Unprocessable` — invalid `name` or `members`.

---

### `DELETE /api/v1/groups/:id`

Delete a group. Its recipe shares are removed with it, so its people lose the access they had only through this group; direct shares and other groups' shares stay.

**Response `204 No Content`**

**Errors:**
- `403 Forbidden` — user is a member, not the owner.
- `404 Not Found` — group does not exist or the user is neither owner nor member.

---

### `DELETE /api/v1/groups/:id/members/me`

A member leaves the group (they were not asked when added). Afterwards the group is gone from their `GET /groups`, and `GET /groups/:id` and `filters.group` return `404` for them. They lose the access the group's recipe shares gave them (see above).

**Response `204 No Content`**

**Errors:**
- `404 Not Found` — group does not exist or the user is not a member (also when calling it a second time).
- `409 Conflict` — user is the owner (an owner can only delete the group).

---

## Meal Plan

The planner (Foodly-FE #658): entries per **local calendar day** (`date` as `YYYY-MM-DD`, no time zone, years 1–9999,
otherwise `422`) and slot. Each entry is a recipe or a free text. Every user has a personal plan, every group
has one plan.

| Plan     | Who reads and writes it                  | Recipes that may be planned                                    |
|----------|------------------------------------------|----------------------------------------------------------------|
| Personal | only the user                            | recipes the user can see                                       |
| Group    | every person of the group (owner, members) | recipes **every current person** of the group can see (`recipe_access`) |

Anyone else gets `404` for the plan's entries and group id. Planning never shares a recipe. Whoever loses access to a
planned recipe later keeps the entry, but reads it as `recipe: { id, name: null, mainImage: null }` („Kein Zugriff“).
Entries of a group go with the group, entries of a recipe go with the recipe, personal entries go with their user.

**Slots** (Foodly-FE #841) are the rows of a day. Each plan has its own, 1 to 12; new users and groups start with
Frühstück, Mittag and Abend. An entry stands in one slot of its plan or in none (`slotId: null`, „Überlegung“).

**`meal`** (`breakfast`, `lunch`, `dinner`) is there for apps from before the slots. Every entry has one, set when it
is put into its slot: that of its slot if it is one of the three standard slots (also after a rename), else that of the
nearest standard slot before it, else `breakfast`; `dinner` in a plan without standard slots. An entry without a slot
keeps the `meal` it had, a new one gets `dinner`. A request with `meal` means the matching standard slot; if that one
is deleted, the entry has no slot and keeps the `meal`.

**Entry** (`MealPlanEntry`):
```json
{
  "id": 12,
  "groupId": 4,
  "date": "2026-12-21",
  "slotId": 9,
  "meal": "dinner",
  "position": 0,
  "servings": 2.5,
  "text": null,
  "createdBy": 2,
  "recipe": { "id": 7, "name": "Linsensuppe", "mainImage": { "id": 3, "hash": "ab12…", "name": null } }
}
```
`groupId: null` = personal plan. A free-text entry has `text` and `recipe: null`; a recipe entry `recipe` and
`text: null`. `servings` (recipe entries only, optional) follows the rules of `sizeNumber`: up to two decimals,
rounded half away from zero, between 0.01 and 9999.99, whole values as JSON integers. `position` orders the entries
of one plan, day and slot; new and moved entries go to the end, ties (two people adding at the same moment) fall back
to the id. `createdBy` becomes `null` when that user is deleted.

### `GET /api/v1/meal-plan?from=2026-12-21&to=2026-12-27[&groupId=4 | &personal=true]`

All entries from `from` to `to` (both included) of the personal plan and the plans of all the caller's groups,
or only one group's plan (`groupId`) or only the personal plan (`personal=true`). Sorted by `date`, the
slot's `position` (entries without a slot last), `position`. Not paginated.

**Response `200 OK`:** `{ "data": [MealPlanEntry, …] }`

**Errors:** `422` — more than 62 days, `to` before `from`, or `groupId` together with `personal=true`; `400` — a date
that is not `YYYY-MM-DD`; `404` — `groupId` of a group the caller is not in.

### `POST /api/v1/meal-plan/entries`

```json
{ "groupId": 4, "date": "2026-12-21", "slotId": 9, "recipeId": 7, "servings": 2.5 }
```
Exactly one of `recipeId` and `text` (trimmed, 1–120 characters), and exactly one of `slotId` (`null` = no slot) and
`meal`. `groupId` omitted or `null` = personal plan. Appended at the end of the slot.

**Response `201 Created`:** the `MealPlanEntry`.

**Errors:**
- `422` — both or neither of `recipeId`/`text`, a text outside 1–120 characters, `servings` on a free-text entry or
  outside the limits, an unknown `meal`, both or neither of `slotId`/`meal`.
- `422` with `code: "SLOT_NOT_IN_PLAN"` — `slotId` is not a slot of this plan (or does not exist).
- `422` with `code: "RECIPE_NOT_VISIBLE"` — personal plan: the caller cannot see the recipe (or it does not exist).
- `422` with `code: "RECIPE_NOT_VISIBLE_TO_GROUP"` — group plan: not every current person of the group can see it.
- `404` — a group the caller is not in.

### `PATCH /api/v1/meal-plan/entries/:id`

```json
{ "date": "2026-12-22", "slotId": 8, "servings": null, "text": "Reste" }
```
Every field optional; `servings: null` clears. `slotId: null` takes the entry out of its slot; `slotId`
and `meal` together are `422`, without both it stays in its slot. A changed date or slot moves the entry to the end of
the target slot; otherwise it keeps its place. `text` only for free-text entries, `servings` only for recipe entries (`422`).
Plan, recipe and kind cannot change: `groupId`, `personal` or `recipeId` in the body is `422` (delete the entry and
create a new one).

**Response `200 OK`:** the `MealPlanEntry`. **Errors:** `422` as above, also `SLOT_NOT_IN_PLAN`; `404` — not an entry
of the caller's plans.

### `DELETE /api/v1/meal-plan/entries/:id`

**Response `204 No Content`.** `404` — not an entry of the caller's plans.

### `GET /api/v1/meal-plan/slots`

The slots of all the caller's plans: the personal plan first, then the groups', each in its order.

**Response `200 OK`:** `{ "data": [MealSlot, …] }`
```json
{
  "id": 9, "groupId": 4, "name": "Abend", "icon": "lucide:moon", "color": "#7c3aed", "position": 2,
  "time": "18:30", "defaultServings": 2.5, "entryCount": 14
}
```
`time` (`HH:MM`, local) and `defaultServings` may be `null`. `entryCount` counts all entries, past ones too.

Every person of a plan manages its slots (#842). Someone else's slot or group is `404`.

### `POST /api/v1/meal-plan/slots`

```json
{ "groupId": 4, "name": "Kaffee", "icon": "lucide:coffee", "color": "#f59e0b", "time": "15:30", "defaultServings": 2 }
```
`groupId` omitted or `null` = personal plan; `time` and `defaultServings` optional. With a `time` the slot is put before
the first slot with a later one, without a later one or without a `time` at the end.

**Response `201 Created`:** the `MealSlot`.

**Errors:**
- `422` — `name` (trimmed) not 1–30 characters, `icon` not `lucide:`, `tabler:` or `fluent:` with a name, `color` not
  `#rrggbb`, `time` not `HH:MM`, `defaultServings` outside 0.01–9999.99.
- `409` with `code: "SLOT_NAME_TAKEN"` — another slot of this plan has the name, regardless of case.
- `409` with `code: "TOO_MANY_SLOTS"` — the plan has 12 slots.

### `PATCH /api/v1/meal-plan/slots/:id`

The same fields without `groupId` (`422`), every one optional; `null` clears `time` and `defaultServings`. A new `time`
places the slot like on creation, once: afterwards the order set by hand counts, and a request without `time`, with
`null` or with the time the slot already has moves nothing.

**Response `200 OK`:** the `MealSlot`. The `position` of other slots may have changed, too. **Errors:** as above.

### `PUT /api/v1/meal-plan/slots/order`

```json
{ "groupId": 4, "ids": [9, 7, 8] }
```
`ids` must be exactly the slots of the plan, else `409` with `code: "SLOTS_CHANGED"` and nothing changes.

**Response `200 OK`:** `{ "data": [MealSlot, …] }`, the plan's slots in the new order.

### `DELETE /api/v1/meal-plan/slots/:id[?moveTo=8 | ?entries=delete]`

`moveTo` appends the slot's entries to another slot of the plan, day by day in their order; `entries=delete` deletes
them with the slot. Either happens together with the deletion or not at all.

**Response `204 No Content`.**

**Errors:**
- `409` with `code: "SLOT_NOT_EMPTY"` — neither parameter and the slot has entries, past ones too.
- `409` with `code: "LAST_SLOT"` — a plan keeps at least one slot.
- `422` — `moveTo` is the slot itself or comes together with `entries`; with `code: "SLOT_NOT_IN_PLAN"` when it is not a
  slot of this plan.

### `POST /api/v1/meal-plan/copy`

```json
{ "groupId": 4, "from": "2026-12-21", "to": "2026-12-27", "targetFrom": "2026-12-28" }
```
Copies the entries from `from` to `to` (both included, at most 31 days) of **one** plan (`groupId` or personal) so
that `from` lands on `targetFrom`, keeping slot, order, text and servings. The copies are appended after entries
already in the target days; the original stays as it is. Recipe entries that may no longer be planned in that plan
(see the table above) are skipped. `createdBy` of the copies is the caller.

Two optional fields (#843):

```json
{ "groupId": null, "from": "2026-12-21", "to": "2026-12-27", "targetFrom": "2026-12-28",
  "target": { "groupId": 4 },
  "assignments": [{ "entryId": 12, "date": "2026-12-30", "slotId": 9 }, { "entryId": 13, "date": "2026-12-28", "slotId": null }] }
```
- `target` — copy into another plan, `groupId: null` for the personal one. What may be planned there decides which
  recipes are skipped. An entry goes to the slot with the same name (regardless of case), without one it has no slot.
- `assignments` — where single entries go: a day of the target range and a slot of the target plan or `null`. They come
  before the rule above; entries without one follow it.

**Response `200 OK`:** `{ "data": [new MealPlanEntry, …], "skipped": 1 }`

**Errors:** `422` — more than 31 days or `to` before `from`; an assignment with a repeated `entryId`, an entry outside
the copied range or a date outside the target range; with `code: "SLOT_NOT_IN_PLAN"` for a slot of another plan. `404` —
a group (`groupId` or `target`) the caller is not in. Nothing is copied then.

---

## Shopping Lists

Shopping lists (Foodly-FE #659), personal or for a group. Items usually come from planned recipes; the FE sends the
amounts already scaled to the planned servings (recipe amount × entry `servings` ÷ recipe size, the same logic as in
the detail and cook mode). Checking off is shared between everyone on the list: the FE polls `GET /shopping-lists/:id`
about every 5 s with `If-None-Match` (a WebSocket may follow later) and checks off offline through its queue.

| List     | Who reads and writes it                    |
|----------|--------------------------------------------|
| Personal | only the user                              |
| Group    | every person of the group (owner, members) |

Everyone else gets `404` for the list, its items and the group id. A list goes with its group (or, personal, its
user); a deleted recipe only removes its entries in `sources`, the item stays as it is.

**List** (`ShoppingList`, the answer of `GET /shopping-lists/:id` and of every write on a list, with its `ETag`):
```json
{
  "id": 3, "groupId": 4, "name": "Wocheneinkauf", "version": 17, "createdBy": 2,
  "updatedAt": "2026-12-16T18:00:00+00:00",
  "categoryOrder": ["gemuese", "obst", "…all 18 categories…", "sonstiges"],
  "items": [
    {
      "id": 41, "position": 0, "name": "Butter", "ingredientId": 12, "category": "backzutaten",
      "defaultCategory": "milchprodukte_eier",
      "amount": 500, "unit": "g", "note": null,
      "checked": true, "checkedBy": 5, "checkedAt": "2026-12-16T18:00:00+00:00",
      "createdBy": 2, "createdAt": "2026-12-16T17:00:00+00:00", "manual": false,
      "sources": [
        { "recipeId": 7, "recipeName": "Kuchen", "mealPlanEntryId": 12, "amount": 200, "unit": "g" },
        { "recipeId": 9, "recipeName": null, "mealPlanEntryId": null, "amount": 0.3, "unit": "kg" }
      ]
    }
  ]
}
```
Items are ordered by `position`, then `id`. `categoryOrder` always holds every category once: the list's own order
(Foodly-FE #856) or the catalog order; a category added to the catalog later comes last in a stored order. `category`
is the one that applies: the list's choice for the ingredient (see `PATCH` below), else the default.
`defaultCategory` is what a reset leads to: the ingredient's catalog category, `sonstiges` without an ingredient.
`amount` has up to three decimals (whole values as JSON integers). `sources` are the recipes (and plan entries) an
item was added for ("für A, B"; "Erstellt aus n Rezepten" = distinct `recipeId`s); `recipeName` is `null` without
access to the recipe. A source's `amount` and `unit` are what it brought along, as sent (#886), shown with up to three decimals; an `amount` of `null`
means without one, or unknown (sources from before migration 035, or parts that do not add up). Editing an item leaves
them alone, so they need not add up to the item. `manual` is `true` once something without a `recipeId` went into the
item. `version` grows with every change of the list, its items or their sources, including cascades
(a deleted recipe or ingredient, a renamed recipe, an ingredient's changed catalog category); it can grow by more than one per request.

### `GET /api/v1/shopping-lists`

The caller's personal lists and the lists of all their groups, sorted by name (case-insensitive). Not paginated.

**Response `200 OK`:**
```json
{ "data": [ { "id": 3, "groupId": 4, "name": "Wocheneinkauf", "openCount": 5, "totalCount": 12, "version": 17,
              "updatedAt": "2026-12-16T18:00:00+00:00" } ] }
```

### `POST /api/v1/shopping-lists`

`{ "name": "Wocheneinkauf", "groupId": 4 }` — `groupId` omitted or `null` = personal. `name` trimmed, 1–60
characters (`422`). **Response `201 Created`:** the list. `404` — a group the caller is not in.

### `GET /api/v1/shopping-lists/:id`

**Response `200 OK`:** the list, with `ETag: "<version>"` and `Cache-Control: private, no-cache`. With a matching
`If-None-Match`: **`304 Not Modified`** with the same `ETag` and no body, without building the list (the cheap path for
polling). CORS allows `If-None-Match` and exposes `ETag` (#624). A reader's access to a source recipe does not move
`version`; the name appears or disappears with the next change.

### `PUT /api/v1/shopping-lists/:id`

`{ "name": "…" }` (1–60 characters). **Response `200 OK`:** the list.

### `PUT /api/v1/shopping-lists/:id/category-order`

`{ "order": ["sonstiges", "gemuese", …] }` — every category exactly once, `sonstiges` anywhere; `null` resets to the
catalog order, sending that order is the same. Applies to this list for everyone who uses it. **Response `200 OK`:** the list. `422` — a missing,
doubled or unknown category, or no `order` field; nothing is stored.

### `DELETE /api/v1/shopping-lists/:id`

**Response `204 No Content`**, with all items.

### `POST /api/v1/shopping-lists/:id/items`

```json
{ "items": [ { "name": "Butter", "ingredientId": 12, "amount": 200, "unit": "g", "note": null,
               "recipeId": 7, "mealPlanEntryId": 12 } ] }
```
Adds 1–200 items in order (a list holds at most 500). `name` 1–200 characters; `amount` > 0 and below 10⁹ (three
decimals); `unit` (≤ 40) and `note` (≤ 500) trimmed, blank = `null`. `recipeId` must be a recipe the caller can see;
`mealPlanEntryId` (needs `recipeId`) an entry of the caller's plans for that recipe. **Merging on the server:**

- An **open** item with the same `ingredientId` and the same unit (case-insensitive; both without unit counts as the
  same) is summed up, if both have an amount or both have none, and gets the new source. The same recipe and plan
  entry again add to their source by the same rules; a share that is unknown stays unknown.
- Units of the same dimension are converted: mass (`g`, `kg`) and volume (`ml`, `l`); the sum is in the base unit
  (`200 g` + `0.3 kg` = `500 g`, `0.5 l` + `250 ml` = `750 ml`).
- Everything else becomes its own line: other units, pieces against grams, free text (no `ingredientId`), an amount
  against none, or a checked existing item.
- A sum that would exceed the amount limit stays a separate line.
- Items of the same batch merge with each other too. Each write locks the list, so two people adding the same
  ingredient at once still get one line.

**Response `200 OK`:** the list. **Errors:** `422` for any invalid item (nothing of the batch is kept).

### `PATCH /api/v1/shopping-lists/:id/items/:itemId`

`{ "checked": true, "name": "…", "amount": 2, "unit": "kg", "note": "…", "category": "obst", "position": 0 }`, every field optional;
`null` clears `amount`, `unit` and `note`. `checked` **sets** the value, it does not toggle: repeating a request (the
offline queue) changes nothing, not even the version. `checked: true` sets `checkedBy`/`checkedAt` (kept when it was
checked already), `false` clears them. `position` moves the item to that index (0 = first, past the end = last) and
numbers the list again. **Response `200 OK`:** the list. `404` — not an item of this list.

`category` (#856) applies to the ingredient in this list, not only to the item: every item with the same
`ingredientId`, or for free text the same name ignoring case, open or checked, gets it, and so do items added later,
also after the last one was deleted. `null` resets to `defaultCategory`; the default itself is not remembered, so
choosing it is the same. Other lists are not affected. Renaming alone keeps an item's category; with `name` in the
same request the choice is remembered for the new name. `422` — an unknown category.

### `DELETE /api/v1/shopping-lists/:id/items/:itemId`

**Response `204 No Content`.**

### `POST /api/v1/shopping-lists/:id/clear-checked`

Deletes the checked items. **Response `200 OK`:** the list.

### `DELETE /api/v1/shopping-lists/:id/recipes/:recipeId`

Takes a recipe off the list (#886): all its sources go, for every plan entry. For each item it was a source of, open or
checked:

1. No other source and not `manual`: the item is deleted, also if its amount was edited.
2. Otherwise the recipe's share is subtracted, with `g`/`kg` and `ml`/`l` converted.
3. If nothing is left (≤ 0 after rounding): with other sources the item gets the sum of their shares, or keeps its
   amount if one is unknown or they do not add up; without other sources it is deleted.
4. If the share is unknown or in a unit that does not convert, the amount stays and only the source goes.

Whoever may edit the list may do this, also without access to the recipe. **Response `200 OK`:** the list. `404` — the
recipe is not on the list.

---

## Admin

Admin API for the owners (Foodly-FE #602): see and fix users, groups and invite codes without database access.

**Who is admin:** every user whose **current** email is in `ADMIN_EMAILS` (comma-separated, case-insensitive,
default empty = nobody). The list is read at startup; the check runs on every request against the stored email
(no JWT claim), so removing an address takes effect after a restart and changing a user's email moves the role at
once. There is no endpoint to grant the role. `GET /users/me` reports it as `isAdmin`.

Admin addresses are **reserved**: emails are not verified, so whoever holds a listed address is admin. Nobody can
register with one or change their own email to one (`403 EMAIL_RESERVED`, case-insensitive); only an admin can give
an account such an address (`PATCH /admin/users/:id`), or it is set in the database. To make an existing account an
admin, add its current email to `ADMIN_EMAILS` and restart. For a fresh install: register first, then add the
address.

All routes are under `/api/v1/admin` and need authentication; every other user gets `403` with code `ADMIN_ONLY`.
Lists use the usual paging (`page`, `limit`, `cursor`) and take `q`, a case-insensitive substring (`%` and `_` are
literal). Not included: deleting users for good, managing recipes or their ownership.

### Users

`AdminUser`:
```json
{
  "id": 2,
  "name": "Anna",
  "email": "anna@example.com",
  "createdAt": "2026-12-01T10:00:00+00:00",
  "disabledAt": null,
  "recipeCount": 12,
  "groupCount": 1,
  "isAdmin": false
}
```
`recipeCount` counts the recipes the user owns, `groupCount` the groups they own or belong to.

- **`GET /admin/users?q=&page=&limit=`** — users by id; `q` matches name or email. Response `{ data: AdminUser[], cursor }`.
- **`PATCH /admin/users/:id`** with `{ "name"?, "email"? }` — same validation as `PATCH /users/me` (`422`), but no
  password, admin addresses allowed, and the user's sessions stay (use `reset-password` to end them). Email used by
  someone else: `409`. Response: `AdminUser`.
- **`POST /admin/users/:id/reset-password`** — sets a random 20-character password and ends all sessions of the
  user (every refresh token revoked). Response `{ "temporaryPassword": "…" }`; it is shown only here.
- **`POST /admin/users/:id/disable`** — sets `disabledAt` (a second call keeps the first date) and ends all sessions.
  From then on login answers `401 ACCOUNT_DISABLED` (only after a correct password), refresh fails (`401`) and running
  access tokens are rejected on every authenticated route (`401 ACCOUNT_DISABLED`). The user's data stays. An admin
  cannot disable themselves (`422`). Response: `AdminUser`.
- **`POST /admin/users/:id/enable`** — clears `disabledAt`; the user can log in again. Response: `AdminUser`.

Unknown user id: `404`.

### Groups

`AdminGroup`: `{ "id": 4, "name": "WG", "ownerId": 2, "memberIds": [3, 5], "recipeCount": 7 }` (`memberIds` without
the owner, `recipeCount` = recipes shared with the group).

- **`GET /admin/groups?q=&page=&limit=`** — groups by name (case-insensitive) and id; `q` matches the name.
- **`PUT /admin/groups/:id`** with `{ "name" }` — renames; same rules as `PUT /groups/:id` (1–60 characters, `422`).
- **`PUT /admin/groups/:id/members`** with `{ "userIds" }` — replaces the members with the rules of `PUT /groups/:id`
  (at most 50, known users, not the owner; otherwise `422`). The owner stays owner.
- **`PUT /admin/groups/:id/owner`** with `{ "userId" }` — makes a member the owner; the previous owner becomes a
  member whose access dates through the group's recipe shares stay as they were. Not a member (or already the
  owner): `422`.
- **`DELETE /admin/groups/:id`** — deletes the group; its recipe shares go with it. `204`.

Each change returns the `AdminGroup`; unknown group id: `404`.

### Invites

`AdminInvite`: `{ "code": "K7M2QX9PLA", "note": "Familie", "createdAt": "…", "usedBy": 5, "usedAt": "…" }` (`usedBy`,
`usedAt` are `null` while unused; `usedBy` is also `null` after that user was deleted).

- **`GET /admin/invites`** — all codes, oldest first. Response `{ data: AdminInvite[] }`.
- **`POST /admin/invites`** with `{ "count": 1–20, "note"? }` — creates codes with the same function as
  `invite create`. `count` outside 1–20 or a note over 200 characters: `422`. Response `201 { data: AdminInvite[] }`.
- **`DELETE /admin/invites/:code`** — deletes an **unused** code (any case). Used: `409`, unknown: `404`.

### Ingredient analysis

Aggregates for curating the ingredient catalog (Foodly-FE #703, part of #529), over all recipes of all users. Only
counts and texts leave the server: no recipe ids, titles, users or amounts. Not paginated (bounded by the distinct
free texts or catalog entries).

- **`GET /admin/ingredient-texts`** — free-text ingredient lines (`ingredient_id` null, text not blank) grouped by
  `key`. Response `{ data: AdminIngredientText[] }`, sorted by `lines` desc, then `key`:
  ```json
  { "key": "zauber pulver", "text": "zauber pulver", "lines": 4, "recipes": 3,
    "units": [ { "unit": "el", "lines": 2 }, { "unit": "tl", "lines": 1 }, { "unit": null, "lines": 1 } ] }
  ```
  `key` = `lower(regexp_replace(btrim(text), '\s+', ' ', 'g'))`, computed in SQL only: the FE passes it on unchanged
  into the catalog change list and the migrations match lines with the same expression. `text` is the most frequent
  spelling (trimmed, spaces collapsed; ties by byte order, uppercase first), `recipes` the distinct recipes among the lines, `units`
  the three most used units by lines (`lower(btrim(unit))` without one trailing `.`, blank = `null`; ties by unit,
  `null` last).
- **`GET /admin/ingredient-usage`** — lines and distinct recipes per linked catalog entry, only entries in use, sorted
  by `ingredientId`. Response `{ data: [ { "ingredientId": 12, "lines": 40, "recipes": 31 } ] }`.

---

## Taxonomy & Metadata (Catalogs)

Global, read-only catalogs. The frontend loads these once at startup (`CatalogProvider`). They are not paginated (bounded in size).

### `GET /api/v1/tags`

Without `q`: the tags with an operator SVG (`svg`, the `svg:` variants since migration 032, always listed, because
texts such as `{Portionen~svg:…}` use them without a recipe tag) and the tags on recipes the user can see as owner, editor or viewer; tags only on other people's private
recipes are not listed, so the list stays small. Unused tags without an SVG drop out. Every variant (#763) is its own
entry.

With `q` (Foodly-FE #694, option A): a **search over all tags of all users**, visible or not, for the tag picker.
`q` is normalized like a tag (trimmed, whitespace collapsed, one leading `#` removed) and matched case-insensitively
against the normalized tag `name`, never the icon ref (`fluent` finds nothing): names that start with `q` come first,
then names that contain it; within each, by `recipeCount` desc, then `id`. All variants of a name are found, each with
its own counts. `limit` (default 10, 1–50, otherwise `422`) caps the results; `sort` is ignored. An empty `q` is the
plain list. `limit` only applies to the search and `sort` only to the plain list (an invalid `sort` is `422` there).
Unused tags are not found, also those with an SVG (since #763).

**Query:** `q`, `limit` (see above); `sort` — `name` (default, by `id`) or `usage` (`ownCount` desc, then
`recipeCount` desc, then `id`).

**Response `200 OK`:**
```json
{
  "data": [
    { "id": "Hauptgericht", "name": "Hauptgericht", "icon": null, "svg": null, "recipeCount": 12, "ownCount": 5 },
    { "id": "Vegan~fluent:1f331", "name": "Vegan", "icon": "fluent:1f331", "svg": null, "recipeCount": 3, "ownCount": 1 },
    { "id": "Portionen~svg:ab12…", "name": "Portionen", "icon": "svg:ab12…", "svg": "ab12…", "recipeCount": 0, "ownCount": 0 }
  ]
}
```

> `tag.id` is `name` or `name~icon` (#763), unique case-insensitively. Show, search and compare `name`, never the id.
> `icon` is the ref (`lucide:…`, `tabler:…`, `fluent:…`, `svg:…` for the operator icons, #764) or `null`. `svg` is a hash/filename of an
> operator icon SVG (`GET /tags/:id/icon`), or `null`. The numbers are global, like hashtags (Foodly-FE #694), in the list and the search:
> `recipeCount` counts **all** recipes with this tag, whether or not the user can see them; `ownCount` the user's own
> among them. Only names and numbers are shown, never which recipes or whose. Tags are created by recipe saves (see
> [`POST /api/v1/recipes`](#post-apiv1recipes)) in the canonical spelling (#714); another spelling of an existing tag
> (`"vegan"`, `" Vegan "`, `"#VEGAN"`) maps to it there, the existing spelling wins and no second tag is created.

---

### `GET /api/v1/ingredients`

List the full ingredient catalog (unpaginated, a few hundred entries). Users cannot add to it, and there are no write
endpoints: the catalog is maintained through migrations. Field reference: [Ingredient (Catalog)](03_Data_Models.md#ingredient-catalog).

**Response `200 OK`:**
```json
{
  "data": [
    { "id": 12, "name": "Zwiebel", "plural": "Zwiebeln", "weightPlural": true, "category": "gemuese",
      "aliases": ["Gemüsezwiebel"], "densityGPerMl": null, "pieceWeightG": 80,
      "unitWeights": [{ "unit": "stück", "grams": 80 }],
      "nutritionPer100g": { "kcal": 40, "fat": 0.1, "saturatedFat": 0.0, "carbs": 9.3, "sugar": 4.2, "protein": 1.1, "fiber": 1.7, "salt": 0.01 },
      "nutritionSource": "USDA FDC 170000" },
    { "id": 13, "name": "Salz", "plural": null, "weightPlural": null, "category": "gewuerze",
      "aliases": [], "densityGPerMl": null, "pieceWeightG": null, "unitWeights": [],
      "nutritionPer100g": null, "nutritionSource": null }
  ]
}
```

`null` always means "unknown", never 0. `nutritionPer100g` is `null` when every value is unknown; otherwise single
unknown values are `null`. Entries are ordered by `id`, aliases in insertion order, unit weights by `unit`.

**Caching:** `ETag` and `304 Not Modified` as described under *Conditional GET (ETag)*.

---

## Media

Images are stored on the server's disk, addressed by content hash. The database stores only the hash (which doubles as the filename). Files are stored in a nested folder structure (e.g. `images/ab/cd/abcdef...`) to avoid directory overload.

### `POST /api/v1/images`

Upload an image. **Requires authentication** (`Authorization: Bearer <token>`). The uploader is recorded as `owner_id`. Body is the raw image binary (`Content-Type: image/jpeg`, `image/png`, or `image/webp`) — not multipart. The format is detected from magic bytes, not the request header; SVG, HTML and anything else is `422`. Max body size: 8 MiB.

Images live only while a recipe (main or gallery image) or a profile picture references them. An unreferenced
image is deleted by the server's hourly cleanup once `IMAGE_ORPHAN_GRACE_HOURS` (default 24) have passed since
its last upload and since a recipe or profile picture last dropped it. Re-uploading the bytes restarts the
clock, so a client holding an image id longer than that (e.g. an old offline save) should re-upload before
saving; a recipe save with a deleted image id gets `422`. Details: `04_Database_Layout.md`, `images`.

**Response `201 Created`** for a new image, **`200 OK`** when re-uploading identical
bytes (the content hash already exists, so the existing row is returned — the upload
is idempotent; the owner stays, but the caller is recorded as an uploader and may use the image in recipes):
```json
{
  "id": 7,
  "hash": "a3f8c2d1e5...",
  "name": null
}
```

**Errors:**
- `401 Unauthorized` — missing or invalid access token.
- `413 QUOTA_EXCEEDED` — the new bytes would take the caller's images (owned, incl. profile picture) over the
  storage quota (`UPLOAD_QUOTA_MB`, default 200). Re-uploading known bytes takes no space and is always accepted.
- `422 Unprocessable Entity` — empty body, or unsupported format (only JPEG, PNG, WEBP).
- `429 TOO_MANY_REQUESTS` — more than 10 uploads in a burst / 1 per minute sustained per client IP.

---

### `GET /api/v1/images/:hash`

Retrieve an image by its content hash. **Public** — no authentication required, so `<img src>` tags work directly. Returns the raw image binary with the appropriate `Content-Type` header. Supports `If-None-Match` / `ETag` for caching (the hash *is* the ETag).

**Response `200 OK`:** *(binary image data)*

**Headers:**
```
Content-Type: image/jpeg
ETag: "a3f8c2d1e5..."
Cache-Control: public, max-age=31536000, immutable
X-Content-Type-Options: nosniff
Content-Security-Policy: sandbox; default-src 'none'
```

> Because images are content-addressed (hash = filename), they are immutable — aggressive caching is safe.

**Errors:**
- `304 Not Modified` — `If-None-Match` matched the current ETag.
- `404 Not Found` — no image with this hash (or malformed hash).

---

### `DELETE /api/v1/images/:hash`

Delete an image by its content hash from both the database and the server's disk.

**Requires authentication** and the caller must be the uploader (owner). Non-owners receive `404` — the existence of someone else's image is never revealed (`404` rather than `403` is intentional).

If the image is still referenced (a user's profile picture, a recipe main image, or a recipe gallery image), the image is kept: the row (including `owner_id`), the file, and the references stay untouched. Once the last reference is gone, the orphan cleanup deletes it after the grace period (see `POST /api/v1/images`); the owner may also retry the delete.

**Response `204 No Content`**

**Errors:**
- `401 Unauthorized` — missing or invalid access token.
- `404 Not Found` — no image with this hash **or** the caller is not the owner.

---

### `GET /api/v1/tags/:id/icon`

Retrieve a tag's SVG icon by tag ID. Returns the raw SVG. Only available for tags where `svg` is non-null.

**Response `200 OK`:** *(raw SVG data)*

**Headers:**
```
Content-Type: image/svg+xml
Cache-Control: public, max-age=86400
X-Content-Type-Options: nosniff
Content-Security-Policy: sandbox; default-src 'none'
```

**Errors:**
- `404 Not Found` — tag has no icon.

> An old id of a renamed tag (`tag_aliases`, #764) serves the icon of the tag it became, so `/tags/Portionen/icon`
> from an old client still works after migration 032.

> Only the `svg:` variants (the operator icons of earlier versions, migration 032) have a file; there is no upload
> endpoint, and other variants carry their icon in the id (`lucide:`, `tabler:`, `fluent:`).
> `PUT /tags/:id/icon` answers `405` (`401` without a token).

---

## URL Import

The server only **fetches** foreign content; the client parses the page itself (`schema.org/Recipe`). Both endpoints
require authentication and are rate limited per user (10 per minute, burst 10; `429 TOO_MANY_REQUESTS` in the
standard envelope; off when `RATE_LIMIT_MODE=disabled`).

Fetch rules (both endpoints): only `http`/`https`. Private, loopback, link-local, carrier-grade-NAT, multicast and
other non-public addresses are refused — checked for the first URL and **after every redirect**, after DNS
resolution, and again by the HTTP client's own resolver (so a name that resolves differently on the second lookup
cannot reach an internal address). Max. 5 redirects, 10 s for the whole download, no system proxy.
`IMPORT_ALLOW_PRIVATE_IPS` exempts single addresses (tests only; empty by default).

Errors (standard envelope):

| Status | `code`                | When                                                               |
|--------|-----------------------|--------------------------------------------------------------------|
| `422`  | `IMPORT_URL_INVALID`  | Not an absolute `http(s)` URL (also as a redirect target)          |
| `422`  | `IMPORT_BLOCKED`      | The address (or a redirect target) is not public                   |
| `422`  | `IMPORT_WRONG_TYPE`   | Page: not `text/html`. Image: `Content-Type` clearly not an image  |
| `502`  | `IMPORT_FETCH_FAILED` | No answer, non-2xx status, too many redirects or timeout           |
| `413`  | `IMPORT_TOO_LARGE`    | Page over 5 MiB, image over 8 MiB                                  |

### `POST /api/v1/import/page`

**Request:** `{ "url": "https://example.com/rezept" }`

**Response `200 OK`:** `{ "url": "https://example.com/rezept/", "html": "<!doctype html>…" }` — `url` is the address
after redirects. The body is decoded as UTF-8 unless the `Content-Type` (or, without a charset there, a
`<meta charset>` in the first 2 KiB) names a Latin-1 / windows-1252 charset.

---

### `POST /api/v1/import/image`

**Request:** `{ "url": "https://example.com/bild.jpg" }`

Downloads the image under the rules above and stores it exactly like `POST /images` (owner = caller; only JPEG, PNG,
WEBP by magic bytes, otherwise `422 UNPROCESSABLE`). **Response** `201 Created` / `200 OK` with `{ "id", "hash",
"name" }`, as for `POST /images`.

---

## Offline Sync

For the initial phase, offline backlog processing is handled via a REST endpoint. WebSockets (WSS) will be introduced in a later phase for live editing.

### `POST /api/v1/sync`

Submit an offline change backlog. The server processes changes sequentially, applying valid ones and dropping conflicting ones.

**Request:**
```json
{
  "changes": [
    {
      "type": "recipe.update",
      "recipeId": 1,
      "timestamp": "2026-06-28T10:00:00+00:00",
      "data": { "name": "Spaghetti Bolognese (updated)" }
    },
    {
      "type": "recipe.create",
      "tempId": "tmp-abc-123",
      "timestamp": "2026-06-28T10:01:00+00:00",
      "data": { "name": "Neues Rezept", "...": "..." }
    }
  ]
}
```

> `tempId` is a client-generated temporary ID for entities created offline. The server maps these to real server-assigned IDs in the response.

**Response `200 OK`:**
```json
{
  "applied": [
    { "index": 0, "status": "applied" },
    { "index": 1, "status": "applied", "serverId": 42, "tempId": "tmp-abc-123" }
  ],
  "dropped": [
    { "index": 2, "reason": "conflict", "message": "Recipe was deleted by another user." }
  ]
}
```

---

## WebSocket Protocol (Future Phase)

Connection: `wss://<host>/api/v1/ws?ticket=<one-time-ticket>`

### Message Envelope

```
client → server (request):  { id: string, type: string, payload?: unknown }
server → client (response): { id: string, ok: boolean, result?: unknown, error?: string }
server → client (event):    { type: string, payload?: unknown }   // no id
```

### Planned Message Types

| Type               | Direction    | Description                                                                         |
|--------------------|--------------|-------------------------------------------------------------------------------------|
| `me`               | request      | Get current user profile                                                            |
| `recipes.list`     | request      | List accessible recipes (preview data)                                              |
| `recipes.get`      | request      | Get full recipe by ID                                                               |
| `categories.list`  | request      | List user's categories                                                              |
| `tags.list`        | request      | List tags (same fields and rules as `GET /tags`: `name`, `icon`, `svg`, #763)       |
| `ingredients.list` | request      | List ingredient catalog                                                             |
| `users.list`       | request      | List all users (for catalog/invite dropdown, deprecated in favor of `users.search`) |
| `users.search`     | request      | Search users by name for invite dropdowns                                           |
| `recipe.updated`   | server event | A recipe the client is subscribed to was changed                                    |
| `recipe.deleted`   | server event | A recipe was deleted                                                                |
| `sync.submit`      | request      | Submit offline change backlog                                                       |

---

## Configuration & Deployment

### Environment Variables

| Variable                | Default                     | Description                                                                 |
|-------------------------|-----------------------------|-----------------------------------------------------------------------------|
| `JWT_SECRET`            | *(auto-generated)*           | Secret used to sign access tokens. Generated on first boot if not set.      |
| `PASSWORD_PEPPER`       | *(auto-generated)*           | Argon2id pepper. Generated on first boot if not set.                        |
| `JWT_EXPIRY_MINUTES`    | `15`                        | Access-token lifetime in minutes. Refresh tokens rotate on use.             |
| `REFRESH_TOKEN_EXPIRY_DAYS` | `30`                    | Refresh-token lifetime in days.                                            |
| `REGISTRATION_MODE`     | `invite`                    | `invite` \| `open` \| `closed` — see `POST /auth/register`. Unknown value aborts startup. |
| `ADMIN_EMAILS`          | *(empty = no admin)*        | Comma-separated admin emails, case-insensitive — see [Admin](#admin). Read at startup. |
| `RATE_LIMIT_MODE`       | `direct`                    | `direct` \| `proxy` \| `disabled` — see below.                              |
| `RATE_LIMIT_PER_SECOND` | `12`                        | Replenish interval in seconds per rate-limit slot (u32).                     |
| `RATE_LIMIT_BURST_SIZE` | `5`                         | Maximum burst of requests before throttling (u32).                           |
| `TRUSTED_PROXIES`       | *(empty)*                   | Comma-separated proxy IPs/CIDRs trusted in `proxy` mode.                    |
| `CORS_ALLOWED_ORIGINS`  | `http://localhost:5173`     | Comma-separated allowed browser origins.                                    |
| `IMAGE_STORAGE_PATH`    | *(app default)*             | Root directory for content-addressed image files.                           |
| `UPLOAD_QUOTA_MB`       | `200`                       | Storage per user for owned images (MiB, > 0); above it uploads get `413`.    |
| `IMAGE_ORPHAN_GRACE_HOURS` | `24`                     | Unreferenced images younger than this (hours, > 0) are kept by the cleanup. |
| `IMAGE_CLEANUP`         | *(on)*                      | `off` disables the hourly orphaned-image cleanup (see 04, `images`).        |
| `DATABASE_URL`          | *(required)*                | PostgreSQL connection string.                                               |
| `IMPORT_ALLOW_PRIVATE_IPS` | *(empty)*                | Comma-separated IPs the URL import may fetch although non-public (tests only). |

### Rate limiting topology (`RATE_LIMIT_MODE`)

The auth endpoints (`register`, `login`, `refresh`) are rate limited per client IP
(default 5/min sustained, burst 5; tunable via `RATE_LIMIT_PER_SECOND` and
`RATE_LIMIT_BURST_SIZE`). How the client IP is resolved depends on deployment:

- **`direct`** — the API is exposed directly. Only the TCP peer IP is used;
  `X-Forwarded-For` / `X-Real-IP` are ignored so a client cannot spoof a fresh
  bucket per request.
- **`proxy`** — the API sits behind a reverse proxy (nginx, Caddy, a load
  balancer). The **rightmost** `X-Forwarded-For` entry is used (the one appended
  by our own proxy), then `X-Real-IP`, then the peer IP. The rightmost entry is
  chosen because anything to its left is client-controlled and spoofable.
  `TRUSTED_PROXIES` lists the proxies whose appended entry may be trusted.
- **`disabled`** — the proxy already rate limits; the API does none. Use this
  only when rate limiting is genuinely handled upstream.

An unknown value fails fast at startup rather than silently choosing a topology.

### HTTPS / production guidance

**Production must serve the API over HTTPS.** JWTs (access + refresh tokens) are
bearer credentials; over plain HTTP anyone on the path can replay them.

The shipped production stack (`deploy/`) terminates TLS in Caddy and runs the backend with
`RATE_LIMIT_MODE=proxy` and `TRUSTED_PROXIES` set to Caddy's fixed compose address. Alternative
setup: TLS terminates at nginx, which proxies to the app on
`127.0.0.1`/localhost:

```nginx
server {
    listen 443 ssl http2;
    server_name api.example.com;

    ssl_certificate     /etc/letsencrypt/live/api.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/api.example.com/privkey.pem;

    client_max_body_size 10M;   # image uploads are capped at 8 MiB in-app

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_set_header Host              $host;
        proxy_set_header X-Real-IP         $remote_addr;
        proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}

server {
    listen 80;
    server_name api.example.com;
    return 301 https://$host$request_uri;
}
```

With that topology set:

```bash
RATE_LIMIT_MODE=proxy
TRUSTED_PROXIES=127.0.0.1,::1
CORS_ALLOWED_ORIGINS=https://app.example.com
```

- `proxy_add_x_forwarded_for` **appends** the real client IP to any client-supplied
  `X-Forwarded-For`; the app trusts only the rightmost entry.
- If the API is exposed directly (no proxy), use `RATE_LIMIT_MODE=direct` and do
  not send forwarded headers.
- `CORS_ALLOWED_ORIGINS` should list only the real frontend origins — never `*` —
  and must be HTTPS origins in production.
- `TRUSTED_PROXIES` should be the narrowest set of proxy addresses possible.

---

## Endpoint Summary

| Method   | Path                                  | Auth | Description                                      |
|----------|---------------------------------------|------|--------------------------------------------------|
| `GET`    | `/api/v1/health`                      | no   | Health check (DB reachable)                      |
| `POST`   | `/api/v1/auth/register`               | no   | Create account                                   |
| `POST`   | `/api/v1/auth/login`                  | no   | Login, get tokens                                |
| `POST`   | `/api/v1/auth/refresh`               | no   | Refresh access token                             |
| `POST`   | `/api/v1/auth/logout`                | yes  | Logout (revoke refresh token)                    |
| `DELETE` | `/api/v1/auth/sessions`              | yes  | Logout all sessions                              |
| `GET`    | `/api/v1/users/me`                    | yes  | Current user profile                             |
| `PATCH`  | `/api/v1/users/me`                    | yes  | Update own profile                               |
| `PUT`    | `/api/v1/users/me`                    | yes  | Replace own profile (name + email required)      |
| `PUT`    | `/api/v1/users/me/profile-picture`    | yes  | Upload/replace profile picture                   |
| `DELETE` | `/api/v1/users/me/profile-picture`    | yes  | Remove profile picture                           |
| `GET`    | `/api/v1/users/me/units`              | yes  | Distinct units from own recipes                  |
| `GET`    | `/api/v1/users/search?q=...`          | yes  | Search users by name (invite dropdown)           |
| `GET`    | `/api/v1/users?ids=2,3,5`             | yes  | Bulk user lookup (id → name/picture)             |
| `GET`    | `/api/v1/recipes`                     | yes  | List recipes (preview, paginated)                |
| `POST`   | `/api/v1/recipes/search`              | yes  | Search/filter/sort recipes (preview, paginated)  |
| `GET`    | `/api/v1/recipes/sync-state`          | yes  | `syncVersion`, `myRole`, `myAccessSince` of all accessible recipes |
| `GET`    | `/api/v1/recipes/:id`                 | yes  | Get full recipe                                  |
| `POST`   | `/api/v1/recipes`                     | yes  | Create recipe                                    |
| `PUT`    | `/api/v1/recipes/:id`                 | yes  | Update recipe                                    |
| `DELETE` | `/api/v1/recipes/:id`                 | yes  | Delete recipe                                    |
| `POST`   | `/api/v1/recipes/:id/copy`            | yes  | Copy recipe to own                               |
| `POST`   | `/api/v1/recipes/from-public-link`    | yes  | Save a publicly shared recipe as own             |
| `PUT`    | `/api/v1/recipes/:id/editors`         | yes  | Set editor list                                  |
| `PUT`    | `/api/v1/recipes/:id/viewers`         | yes  | Set viewer list                                  |
| `PUT`    | `/api/v1/recipes/:id/groups`          | yes  | Set editor and viewer groups                     |
| `DELETE` | `/api/v1/recipes/:id/members/me`      | yes  | Leave a recipe share (editor/viewer)             |
| `GET`    | `/api/v1/recipes/:id/access`          | yes  | Shared categories passing it on (owner/editor)   |
| `PUT`    | `/api/v1/recipes/:id/owner`           | yes  | Transfer ownership to an editor                  |
| `GET`    | `/api/v1/recipes/:id/public-links`    | yes  | List active public links (owner/editor)          |
| `POST`   | `/api/v1/recipes/:id/public-links`    | yes  | Create public link (owner/editor)                |
| `DELETE` | `/api/v1/recipes/:id/public-links/:lid` | yes | Revoke public link (owner/editor)               |
| `GET`    | `/api/v1/public/recipes/:token`       | no   | Read recipe via public link (rate limited)       |
| `GET`    | `/api/v1/recipes/:id/invites`         | yes  | List active invite links (owner/editor)          |
| `POST`   | `/api/v1/recipes/:id/invites`         | yes  | Create invite link (owner/editor)                |
| `DELETE` | `/api/v1/recipes/:id/invites/:inviteId` | yes | Revoke invite link (owner/editor)               |
| `GET`    | `/api/v1/public/invites/:token`       | no   | Preview an invite link (rate limited)            |
| `POST`   | `/api/v1/invites/:token/accept`       | yes  | Accept an invite link                            |
| `GET`    | `/api/v1/public/categories/:token`    | no   | Read category via public link (rate limited)     |
| `GET`    | `/api/v1/public/categories/:token/recipes/:rid` | no | One of its recipes (rate limited)        |
| `PUT`    | `/api/v1/recipes/:id/ratings/me`      | yes  | Set own rating                                   |
| `DELETE` | `/api/v1/recipes/:id/ratings/me`      | yes  | Remove own rating                                |
| `GET`    | `/api/v1/recipes/:id/notes/me`        | yes  | Own private note                                 |
| `PUT`    | `/api/v1/recipes/:id/notes/me`        | yes  | Set own note (empty text deletes it)             |
| `GET`    | `/api/v1/recipes/:id/comments`        | yes  | List comments (oldest first, paginated)          |
| `POST`   | `/api/v1/recipes/:id/comments`        | yes  | Add comment                                      |
| `DELETE` | `/api/v1/recipes/:id/comments/:cid`   | yes  | Delete comment (author or recipe owner)          |
| `GET`    | `/api/v1/categories`                  | yes  | List own categories, on request shared ones too  |
| `POST`   | `/api/v1/categories`                  | yes  | Create category                                  |
| `PUT`    | `/api/v1/categories/:id`              | yes  | Update category metadata                         |
| `DELETE` | `/api/v1/categories/:id`              | yes  | Delete category                                  |
| `PUT`    | `/api/v1/categories/:id/recipes`      | yes  | Set order and recipes of a category (owner)      |
| `PUT`    | `/api/v1/categories/:id/recipes/:rid` | yes  | Add a recipe (owner/editor)                      |
| `DELETE` | `/api/v1/categories/:id/recipes/:rid` | yes  | Remove a recipe (owner, editor own ones)         |
| `PUT`    | `/api/v1/categories/order`            | yes  | Reorder categories                               |
| `GET`    | `/api/v1/categories/:id/members`      | yes  | People and groups of a category                  |
| `PUT`    | `/api/v1/categories/:id/members/:uid` | yes  | Share with a person, change the role (owner)     |
| `DELETE` | `/api/v1/categories/:id/members/:uid` | yes  | Remove a person (owner)                          |
| `DELETE` | `/api/v1/categories/:id/members/me`   | yes  | Leave a shared category                          |
| `PUT`    | `/api/v1/categories/:id/groups/:gid`  | yes  | Share with a group, change the role (owner)      |
| `DELETE` | `/api/v1/categories/:id/groups/:gid`  | yes  | Remove a group (owner)                           |
| `PUT`    | `/api/v1/categories/:id/owner`        | yes  | Transfer the category to an editor               |
| `GET`    | `/api/v1/categories/:id/invites`      | yes  | List active invite links (owner)                 |
| `POST`   | `/api/v1/categories/:id/invites`      | yes  | Create invite link (owner)                       |
| `DELETE` | `/api/v1/categories/:id/invites/:iid` | yes  | Revoke invite link (owner)                       |
| `GET`    | `/api/v1/categories/:id/public-links` | yes  | List active public links (owner)                 |
| `POST`   | `/api/v1/categories/:id/public-links` | yes  | Create public link (owner)                       |
| `DELETE` | `/api/v1/categories/:id/public-links/:lid` | yes | Revoke public link (owner)                   |
| `GET`    | `/api/v1/groups`                      | yes  | List own groups                                  |
| `GET`    | `/api/v1/groups/:id`                  | yes  | Get one group                                    |
| `POST`   | `/api/v1/groups`                      | yes  | Create group                                     |
| `PUT`    | `/api/v1/groups/:id`                  | yes  | Update group                                     |
| `DELETE` | `/api/v1/groups/:id`                  | yes  | Delete group                                     |
| `DELETE` | `/api/v1/groups/:id/members/me`       | yes  | Leave a group (member)                           |
| `GET`    | `/api/v1/meal-plan`                   | yes  | Plan entries of a date range                     |
| `POST`   | `/api/v1/meal-plan/entries`           | yes  | Plan a recipe or a free text                     |
| `PATCH`  | `/api/v1/meal-plan/entries/:id`       | yes  | Move or change an entry                          |
| `DELETE` | `/api/v1/meal-plan/entries/:id`       | yes  | Delete an entry                                  |
| `GET`    | `/api/v1/meal-plan/slots`             | yes  | Slots of all the caller's plans                  |
| `POST`   | `/api/v1/meal-plan/slots`             | yes  | Create a slot                                    |
| `PATCH`  | `/api/v1/meal-plan/slots/:id`         | yes  | Change a slot                                    |
| `PUT`    | `/api/v1/meal-plan/slots/order`       | yes  | Reorder the slots of a plan                      |
| `DELETE` | `/api/v1/meal-plan/slots/:id`         | yes  | Delete a slot, moving or deleting its entries    |
| `POST`   | `/api/v1/meal-plan/copy`              | yes  | Copy a date range, also into another plan        |
| `GET`    | `/api/v1/shopping-lists`              | yes  | Own and group shopping lists with counts         |
| `POST`   | `/api/v1/shopping-lists`              | yes  | Create a list                                    |
| `GET`    | `/api/v1/shopping-lists/:id`          | yes  | List with items (ETag/304 for polling)           |
| `PUT`    | `/api/v1/shopping-lists/:id`          | yes  | Rename a list                                    |
| `PUT`    | `/api/v1/shopping-lists/:id/category-order` | yes | Set or reset the list's category order      |
| `DELETE` | `/api/v1/shopping-lists/:id`          | yes  | Delete a list                                    |
| `POST`   | `/api/v1/shopping-lists/:id/items`    | yes  | Add items (merged on the server)                 |
| `PATCH`  | `/api/v1/shopping-lists/:id/items/:itemId` | yes | Check, edit or move an item                  |
| `DELETE` | `/api/v1/shopping-lists/:id/items/:itemId` | yes | Delete an item                               |
| `POST`   | `/api/v1/shopping-lists/:id/clear-checked` | yes | Delete checked items                         |
| `DELETE` | `/api/v1/shopping-lists/:id/recipes/:recipeId` | yes | Take a recipe off the list               |
| `GET`    | `/api/v1/admin/users`                 | admin | List/search users                               |
| `PATCH`  | `/api/v1/admin/users/:id`             | admin | Edit name/email                                 |
| `POST`   | `/api/v1/admin/users/:id/reset-password` | admin | Temporary password, end sessions             |
| `POST`   | `/api/v1/admin/users/:id/disable`     | admin | Disable account                                  |
| `POST`   | `/api/v1/admin/users/:id/enable`      | admin | Enable account                                   |
| `GET`    | `/api/v1/admin/groups`                | admin | List/search groups                               |
| `PUT`    | `/api/v1/admin/groups/:id`            | admin | Rename group                                     |
| `DELETE` | `/api/v1/admin/groups/:id`            | admin | Delete group                                     |
| `PUT`    | `/api/v1/admin/groups/:id/members`    | admin | Replace members                                  |
| `PUT`    | `/api/v1/admin/groups/:id/owner`      | admin | Make a member the owner                          |
| `GET`    | `/api/v1/admin/invites`               | admin | List invite codes                                |
| `POST`   | `/api/v1/admin/invites`               | admin | Create invite codes                              |
| `DELETE` | `/api/v1/admin/invites/:code`         | admin | Delete unused invite code                        |
| `GET`    | `/api/v1/admin/ingredient-texts`      | admin | Free-text ingredient lines, aggregated           |
| `GET`    | `/api/v1/admin/ingredient-usage`      | admin | Lines and recipes per catalog entry              |
| `GET`    | `/api/v1/tags`                        | yes  | List tags (or search all with `q`), global counts |
| `GET`    | `/api/v1/tags/:id/icon`               | yes  | Get tag SVG icon                                 |
| `GET`    | `/api/v1/ingredients`                 | yes  | List ingredient catalog                          |
| `POST`   | `/api/v1/images`                      | yes  | Upload image (records owner)                     |
| `GET`    | `/api/v1/images/:hash`                | no   | Get image by hash (public, cacheable)            |
| `DELETE` | `/api/v1/images/:hash`                | yes  | Delete image (owner only; non-owner 404)         |
| `POST`   | `/api/v1/import/page`                 | yes  | Fetch a foreign page for the URL import          |
| `POST`   | `/api/v1/import/image`                | yes  | Fetch and store a foreign image (like upload)    |
| `POST`   | `/api/v1/sync`                        | yes  | Submit offline change backlog                    |
