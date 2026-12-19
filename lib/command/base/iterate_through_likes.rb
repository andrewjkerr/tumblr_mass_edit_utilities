# typed: strict

class Command; end;
class Command::Base; end;
class Command::Base::IterateThroughLikes < Command
  extend T::Sig

  # The likes endpoint returns at most 20 likes per request.
  LIKES_PAGE_LIMIT = T.let(20, Integer)

  # Hard ceiling on total pages fetched, as a last-resort guard against any pagination bug.
  MAX_LOOP_ITERATIONS = T.let(2000, Integer)

  sig {params(options: Options, config: Config, client: TumblrClient, block: T.proc.params(post: Post).void).void}
  def call(options, config, client, &block)
    # Page with the `before` cursor (a "liked at" timestamp) rather than `offset`. Offsets shift
    # as likes are removed, which makes later pages skip likes; the cursor is stable. When we
    # have a start date, start the query there so we never page through recent likes at all.
    page_query_params = PageQueryParams.new(
      limit: LIKES_PAGE_LIMIT,
      before: options.beginning_timestamp,
    )

    stats = T.let(Stats.new, Stats)

    response = client.likes(page_query_params)

    begin
      loop do
        # ++ loop_iterations
        stats.loop_iterations += 1
        puts "New interation: #{stats.loop_iterations}" if options.verbose

        if stats.loop_iterations > MAX_LOOP_ITERATIONS
          puts "Hit max loop iterations (#{MAX_LOOP_ITERATIONS}); stopping to avoid an infinite loop."
          break
        end

        # if there are no more posts, break!
        unless response.has_posts?
          puts "No more posts!" if options.verbose
          break
        end

        # += total_posts
        stats.total_posts += response.posts.size

        response.posts.each do |post|
          next if should_skip_post?(options, post)

          yield(post)

          # ++ posts_updated
          stats.posts_updated += 1
        end

        # ok, let's move onto the next page if we have one!
        next_before = response.next_before
        if next_before.nil? || next_before == page_query_params.before
          # no cursor, or a cursor that didn't move: we'd just re-fetch the same page forever.
          puts "No next page!" if options.verbose
          break
        end

        page_query_params.before = next_before

        # andddd get the next response!
        response = client.likes(page_query_params)
      end
    rescue => e
      puts "Ruh roh, we error'd! Printing stats & bailing..."
      stats.print!
      raise
    end

    stats.print!
  end

  sig {params(options: Options, post: Post).returns(T::Boolean)}
  def should_skip_post?(options, post)
    # Beginning timestamp is nil if it's not set and, since that's the only way we skip
    # posts, just return false if it's nil.
    beginning_timestamp = options.beginning_timestamp
    return false if beginning_timestamp.nil?

    # We filter on when the post was *liked*, not when it was published. If we can't tell
    # when it was liked, play it safe and leave it alone.
    liked_timestamp = post.liked_timestamp
    return true if liked_timestamp.nil?

    liked_timestamp > beginning_timestamp
  end
end
