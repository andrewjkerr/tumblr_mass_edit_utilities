# Tumblr Mass Edit Utilities

**⚠️ Warning: Use at your own risk! Not thoroughly tested!** I do not recommend running on a blog you might actually care about.

This is a collection of utilities ("commands") to mass edit posts on a Tumblr blog.

There are currently three commands that are supported:

1. `ClearLikes`: Unlikes all previously liked posts.
1. `PrivatizePosts`: Turns all published posts private.
1. `UpdateCommunityLabels`: Updates the community labels on all published posts.

Each command allows for an optional tag & start date to filter on which published posts are being updated.

## Instructions

1. Run `bundle install` to install the gems!
1. Copy `config/application_config.sample.rb` to `config/application_config.rb`.
1. Add your Tumblr API keys & Tumblr OAuth tokens to that configuration file.
    * If you have more than 1k posts that you want to make private, you'll need to have "backup" API keys & OAuth tokens by adding more than one set of credentials to the config. I recommend having at least one set of key per every ~950 posts or so.
        * ⚠️ Please take caution when doing this! This may be against Tumblr's terms of service.
1. Change the `tumblr_blog_url` in the configuration file to your blog URL.

### ClearLikes

To run the ClearLikes command, use the `ClearLikes` argument:

1. Run `ruby script.rb ClearLikes --state_date=YYYY-MM-DD`
    * `ruby script.rb ClearLikes --help` will list all of the available options.

### PrivatizePosts

To run the PrivatizePosts command, use the `PrivatizePosts` argument:

1. Run `ruby script.rb PrivatizePosts --state_date=YYYY-MM-DD`
    * `ruby script.rb PrivatizePosts --help` will list all of the available options.

### UpdateCommunityLabels

*Note: This is currently not supported by non-official API clients. Keep an eye on [Tumblr's public API documentation](https://github.com/tumblr/docs) for when this is supported.*

To run the UpdateCommunityLabels command, use the `UpdateCommunityLabels` argument:

1. Run `ruby script.rb UpdateCommunityLabels --community_labels=sexual_themes,violence,drug_use`
    * `ruby script.rb UpdateCommunityLabels --help` will list all of the available options.

## Development

If you'd like to contribute, you'll probably want to get Sorbet up and running by either...:

1. Use VSCode and install `watchman` (`brew install watchman` on macOS) & the Sorbet extension
1. Add a pre-commit hook that runs `srb tc`

### Adding a new utility

If you'd like to add a new utility, please...:

* Add a new command in `lib/command` with the following structure:

```ruby
# typed: strict

class Command::NewCommand < Command
  extend T::Sig

  sig {params(options: Options, config: Config, client: TumblrClient).void}
  def call(options, config, client)
    Base::IterateThroughPosts.call(options, config, client) do |post|
      puts "Updating post #{post.id} (#{post.post_url})" if options.verbose
      # do something
    end
  end
end
```

* Add the command to the `Command::Command` enum in `lib/lib/command.rb`:

```diff
 class Command < T::Enum
   enums do
     PrivatizePosts = new
     UpdateCommunityLabels = new
+    NewCommand = new
   end
 end
```

* Add the new file to `lib/tumblr_utilties.rb` to ensure it's loaded:

```ruby
# note, order matters!
require_relative('command/new_command.rb')
```

* Add the new command call to the entry `script.rb` file:

```ruby
when Command::Command::NewCommand
  Command::NewCommand.call(options, config, client)
```

* And then you can call it via:

```bash
ruby script.rb NewCommand
```

## Need help?

File an issue! I'm more than happy to assist where I can. :)

## Rust web app

A multi-user website version of PrivatizePosts lives in [`site/`](site/). People log in with
Tumblr, pick a blog and a background worker makes its published posts private, a page at a
time, staying within Tumblr's rate limits. It is invite-only and separate from the Ruby CLI
above, which is unchanged.

```bash
cd site
cp .env.example .env        # fill in the Tumblr app credentials and two random secrets
docker compose up --build   # Postgres, migrations, the website (127.0.0.1:3001) and the worker
```

Without Docker: `docker compose up -d db`, then `cargo run -- migrate`, `cargo run -- serve`
and, in another terminal, `cargo run -- worker`. Run only one worker. Put `tailscale serve` (or
any HTTPS proxy) in front of port 3001: the login cookie requires HTTPS. Tests need Postgres:
`cargo test`.

Jobs that really change posts stay switched off (dry runs only) until you set `ALLOW_EDITS=true`; do that after the manual Tumblr checks below. Behind a proxy such as `tailscale serve`, also set `TRUST_FORWARDED_FOR=true`.

Set `BASE_URL` to the public HTTPS address and register `BASE_URL/auth/callback` as the redirect
URL of your Tumblr app. Add the Tumblr usernames you want to let in to `ALLOWED_TUMBLR_NAMES`.
See [`site/docs/tumblr-api-notes.md`](site/docs/tumblr-api-notes.md) for the checks to run
against the real Tumblr API before trusting it with a real blog.

