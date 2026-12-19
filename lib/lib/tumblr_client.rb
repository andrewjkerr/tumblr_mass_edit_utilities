# typed: strict

class TumblrClient
  extend T::Sig

  sig {returns(Tumblr::Client)}
  attr_reader :client

  sig {params(tumblr_api_credentials: T::Array[TumblrApiCredential], options: Options).void}
  def initialize(tumblr_api_credentials, options)
    @tumblr_api_credentials = tumblr_api_credentials
    @options = options

    # we validate whether or not we actually have credentials when we load the config
    # so we can use `T.must`
    first_tumblr_api_credential = T.must(@tumblr_api_credentials.shift)

    # _technically_ we could just call client_from_next_creds! here but Sorbet complains
    # and I don't want to define @client as nilable :sob:
    @client = T.let(
      TumblrClient.client_from_tumblr_api_credential(first_tumblr_api_credential),
      Tumblr::Client
    )
  end

  sig {params(tumblr_api_credential: TumblrApiCredential).returns(Tumblr::Client)}
  def self.client_from_tumblr_api_credential(tumblr_api_credential)
    # note to self - serialize gives you T::Hash[String, T.untyped]
    Tumblr::Client.new(tumblr_api_credential.serialize.transform_keys(&:to_sym))
  end

  sig {params(tumblelog_url: String, next_page_params: PageQueryParams).returns(Response::Posts)}
  def posts(tumblelog_url, next_page_params)
    response = make_request do
      @client.posts(tumblelog_url, next_page_params.serialize.transform_keys(&:to_sym))
    end

    posts = Post.from_response_posts_array(response.dig('posts') || T.let([], T::Array[Post]))
    next_page_number = response.dig('_links', 'next', 'query_params', 'page_number')

    return Response::Posts.new(
      posts: posts,
      next_page_number: next_page_number,
    )
  end

  sig {params(next_page_params: PageQueryParams).returns(Response::Posts)}
  def likes(next_page_params)
    response = make_request do
      @client.likes(next_page_params.serialize.transform_keys(&:to_sym))
    end
    raise_if_error!(response, 'fetching likes')

    posts = Post.from_response_posts_array(response.dig('liked_posts') || T.let([], T::Array[Post]))
    next_before = response.dig('_links', 'next', 'query_params', 'before')&.to_i
    next_after = response.dig('_links', 'next', 'query_params', 'after')&.to_i

    return Response::Posts.new(
      posts: posts,
      next_before: next_before,
      next_after: next_after,
    )
  end

  sig do
    params(
      tumblelog_url: String,
      post_id: String,
      state: T.nilable(Post::State)
    ).void
  end
  def edit(tumblelog_url, post_id, state: nil)
    payload = {id: post_id}
    payload[:state] = state.serialize unless state.nil?
    make_request {@client.edit(tumblelog_url, payload)}
  end

  sig do
    params(post: Post).void
  end
  def unlike(post)
    response = make_request {@client.unlike(post.id, post.reblog_key)}
    raise_if_error!(response, "unliking post #{post.id}")
  end

  sig {void}
  def client_from_next_creds!
    # get the next set of credentials; throw an error if there are none!
    new_tumblr_api_creds = @tumblr_api_credentials.shift
    raise 'No more Tumblr API credentials to use' if new_tumblr_api_creds.nil?

    puts "Switching API creds. Remaining creds: #{@tumblr_api_credentials.size}" if @options.verbose

    # instantiate a new client to use
    @client = TumblrClient.client_from_tumblr_api_credential(new_tumblr_api_creds)
  end

  private
    # make_request hands back an error as a plain hash ({"status" => ..., "message" => ...}) once
    # it gives up retrying. Treat that as a failure instead of carrying on as if it succeeded.
    sig {params(response: T::Hash[String, T.untyped], action: String).void}
    def raise_if_error!(response, action)
      return unless response.key?('status') && response.key?('message')

      raise "Tumblr API error while #{action}: #{response['status']} #{response['message']}"
    end

    sig {params(block: Proc).returns(T::Hash[String, T.untyped])}
    def make_request(&block)
      response = Response.from_response_hash(block.call)
      return response unless response.is_a?(Response::Error)

      if is_unauthorized?(response)
        # This credential has been rejected, so there's no point waiting: go straight to the next one.
        puts 'Credentials rejected (401). Trying a new client...' if @options.verbose
      else
        unless is_rate_limited?(response)
          puts "Funky error: #{response.serialize}"
          return response.serialize
        end

        # Sleep once to give a potential IP-based rate limit time to clear
        puts 'Potentially IP rate limited. Sleeping for 60 seconds...' if @options.verbose
        sleep(60)
        response = Response.from_response_hash(block.call)
        return response unless response.is_a?(Response::Error)
      end

      # If still rate limited (or rejected), rotate through the remaining credentials. A credential
      # that has been rejected is skipped; we only give up once we run out of credentials.
      while is_rate_limited?(response) || is_unauthorized?(response)
        if is_unauthorized?(response)
          puts 'Credentials rejected (401). Trying a new client...' if @options.verbose
        else
          puts 'Potentially API key rate limited. Trying a new client...' if @options.verbose
        end
        client_from_next_creds!
        loop_response = Response.from_response_hash(block.call)
        return loop_response unless loop_response.is_a?(Response::Error)
        response = loop_response
      end

      puts "Funky error: #{response.serialize}"
      response.serialize
    end

    sig {params(response: Response::Error).returns(T::Boolean)}
    def is_unauthorized?(response)
      response.status === 401
    end

    sig {params(response: Response::Error).returns(T::Boolean)}
    def is_rate_limited?(response)
      # check to see if we're rate limited!
      response.status === 429 && response.message === 'Limit Exceeded'
    end
end
