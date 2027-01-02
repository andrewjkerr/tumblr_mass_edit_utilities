# Tumblr API notes

Facts about Tumblr's API that the code depends on. **Status: verified** means someone ran it
against the real API; **unverified** means it comes from the docs or an assumption and the
automated tests only use a fake Tumblr (wiremock).

## Verified from Tumblr's docs (2026-12-26), not yet against the live API

- Authorize URL `https://www.tumblr.com/oauth2/authorize`; token URL `https://api.tumblr.com/v2/oauth2/token`.
- Scopes `basic write offline_access`; access tokens last about 42 minutes (`expires_in: 2520` in the docs example); refresh tokens need `offline_access`.
- Rate limits per app: 1,000 calls/hour, 5,000/day; per IP 300/minute.

## To verify by hand (needs the owner's Tumblr app; run the site and log in once)

How: register a development Tumblr app with redirect URL `<BASE_URL>/auth/callback`
(`BASE_URL` = the `tailscale serve` HTTPS address), set the env vars in `.env`, run
`cargo run -- migrate && cargo run -- serve`, open the site and click "Log in with Tumblr".

- [x] Redirect URL (checked 2027-01-01): `http://localhost:3001/auth/callback` is accepted and
      a full login works, with `BASE_URL=http://localhost:3001`. The tailnet HTTPS URL was
      **not tried**. `BASE_URL` must equal the registered URL exactly, and the session cookie
      is `Secure`, so use Chrome or Firefox for localhost (Safari refuses it over plain HTTP).
- [x] PKCE (checked 2027-01-01): login succeeds with `USE_PKCE=true` (the default), so Tumblr
      accepts the `code_challenge` (S256). Not checked: whether it is *required*.
- [ ] Does the refresh response contain a *new* refresh token each time (rotation)? The code
      stores whatever comes back either way.
- [x] `GET /v2/user/info` (checked 2027-01-01): the login completes and the blog list is
      stored, so `name` and `blogs[]` with `name`, `url`, `primary` decode as expected.

## To verify before running PrivatizePosts on any real blog (needs a throwaway blog)

See `examples/probe_paging.rs` (Task 7).

- [ ] Does a privatized post drop out of the posts list, shifting `page_number` paging?
- [ ] Does legacy `POST /v2/blog/{blog}/post/edit` with `state=private` alter posts written in the newer NPF format?
