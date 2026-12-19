# typed: strict

class Command::ClearLikes < Command
  extend T::Sig

  sig {params(options: Options, config: Config, client: TumblrClient).void}
  def call(options, config, client)
    Base::IterateThroughLikes.call(options, config, client) do |post|
      if options.dry_run
        puts "[dry run] Would unlike #{post.id} (#{post.post_url})"
      else
        puts "Unliking #{post.id} (#{post.post_url})" if options.verbose
        client.unlike(post)
      end
    end
  end
end
