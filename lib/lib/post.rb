# typed: strict

# todo: Actually fill this Struct out 😅
class Post < T::Struct
  extend T::Sig

  class State < T::Enum
    enums do
      PRIVATE = new
      PUBLISHED = new
    end
  end

  const :id, String
  const :post_url, String
  const :reblog_key, String
  const :state, State
  const :is_pinned, T::Boolean
  const :date, String
  # Only present on posts returned from the likes endpoint: when the post was liked.
  const :liked_timestamp, T.nilable(Integer), default: nil

  sig {params(posts: T::Array[T::Hash[String, T.untyped]]).returns(T::Array[Post])}
  def self.from_response_posts_array(posts)
    posts.map {|post| Post.from_hash(post)}
  end

  sig {params(post: T::Hash[String, T.untyped]).returns(Post)}
  def self.from_hash(post)
    Post.new(
      id: post.dig('id_string'),
      post_url: post.dig('post_url'),
      reblog_key: post.dig('reblog_key'),
      state: State.deserialize(post.dig('state')),
      is_pinned: post.dig('is_pinned') || false,
      date: post.dig('date'),
      liked_timestamp: post.dig('liked_timestamp')&.to_i,
    )
  end
end
