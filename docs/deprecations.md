# Deprecations

Relays and clients update at different times, so an old client can meet a new
relay, and a new client an old relay. This page lists the relay features that
will be removed, what replaces each one, and what must be true first.

## How a feature is removed

1. The relay adds the replacement and advertises it in its NIP-11 document, so
   clients check for support, not for a version.
2. Clients use the replacement, and fall back to the old feature only when the
   relay gives no usable answer.
3. The relay counts requests to the old HTTP endpoint in
   `buzz_deprecated_requests_total{endpoint="..."}`.
4. The relay removes the old feature when its removal conditions hold. The
   release notes of that relay version say so.
5. Clients drop the fallback when they stop supporting relays that lack the
   replacement.

If you run your own relay, check the count before you install a version that
removes something. It counts every request to the endpoint, and doesn't say
which client sent it. An updated client also sends one when it gets no answer
from the replacement, such as after a timeout or a 503.

## Due for removal

| Feature | Replacement | Advertised as | Counted as |
|---------|-------------|---------------|------------|
| `GET /api/admin/v1/probe` | [NIP-SR](nips/NIP-SR.md) staff role | `nip-sr` | `admin_probe` |

### `GET /api/admin/v1/probe`

- **Why:** with `BUZZ_ADMIN_AUTH=nip98`, a client that asks it whether to show
  staff screens gets a 403 for everyone who isn't staff.
- **Remove when:** a released desktop app uses NIP-SR, and few requests remain.
- **Effect on old clients:** it depends on `BUZZ_ADMIN_AUTH`.
  - `nip98`: staff on an older app lose the staff screens until they update.
    Nobody else sees a change.
  - `disabled`: an older app shows everyone Reports, Feedback and Communities,
    read-only. Those screens go away, and updating doesn't bring them back,
    because NIP-SR reports nobody as staff in this mode. Use the web dashboard
    instead. It doesn't call `/probe`, and stays read-only.
