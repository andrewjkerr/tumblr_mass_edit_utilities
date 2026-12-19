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
    # Walk the likes from the oldest to the newest. `sort_order=asc` is undocumented but honoured
    # by the API, and paging forward with the `after` cursor (a "liked at" timestamp) stays stable
    # while we unlike things (offsets shift as likes are removed, and are capped at 1000).
    # Because the likes come back oldest-first, the first like newer than our cutoff means we're done.
    page_query_params = PageQueryParams.new(
      limit: LIKES_PAGE_LIMIT,
      sort_order: 'asc',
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

        verify_ascending!(response.posts)

        # += total_posts
        stats.total_posts += response.posts.size

        reached_cutoff = T.let(false, T::Boolean)
        response.posts.each do |post|
          if past_cutoff?(options, post)
            reached_cutoff = true
            break
          end

          # We can't tell when this one was liked, so play it safe and leave it alone.
          next if unknown_like_time?(options, post)

          yield(post)

          # ++ posts_updated
          stats.posts_updated += 1
        end

        if reached_cutoff
          puts "Reached likes newer than the start date; stopping." if options.verbose
          break
        end

        # ok, let's move onto the next page if we have one!
        next_after = response.next_after
        if next_after.nil? || next_after == page_query_params.after
          # no cursor, or a cursor that didn't move: we'd just re-fetch the same page forever.
          puts "No next page!" if options.verbose
          break
        end

        page_query_params.after = next_after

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

  # True once we've hit a like made after the start date. Likes arrive oldest-first, so
  # everything from here on is newer too.
  sig {params(options: Options, post: Post).returns(T::Boolean)}
  def past_cutoff?(options, post)
    beginning_timestamp = options.beginning_timestamp
    liked_timestamp = post.liked_timestamp
    return false if beginning_timestamp.nil? || liked_timestamp.nil?

    liked_timestamp > beginning_timestamp
  end

  # With a start date set, a like with no timestamp can't be safely compared, so it's skipped.
  sig {params(options: Options, post: Post).returns(T::Boolean)}
  def unknown_like_time?(options, post)
    !options.beginning_timestamp.nil? && post.liked_timestamp.nil?
  end

  # `sort_order` isn't documented, and the API silently ignores values it doesn't know. If it ever
  # stops working we'd get newest-first likes, so refuse to carry on rather than unlike the wrong ones.
  sig {params(posts: T::Array[Post]).void}
  def verify_ascending!(posts)
    timestamps = posts.filter_map(&:liked_timestamp)
    return if timestamps == timestamps.sort

    raise 'Likes came back out of order; the API is no longer honouring sort_order=asc. Stopping before unliking anything.'
  end
end
