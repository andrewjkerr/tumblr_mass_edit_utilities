# typed: false
require 'spec_helper'

RSpec.describe Command::Base::IterateThroughLikes do
  let(:credential) do
    TumblrApiCredential.new(
      consumer_key: 'k', consumer_secret: 's',
      oauth_token: 't', oauth_token_secret: 'ts',
    )
  end
  let(:options) { Options.new(command: Command::Command::ClearLikes) }
  let(:config) { Config.new(tumblr_blog_url: 'example.tumblr.com', tumblr_api_credentials: [credential]) }

  let(:tumblr_api_double) do
    Tumblr::Client.new(consumer_key: 'k', consumer_secret: 's', oauth_token: 't', oauth_token_secret: 'ts')
  end
  let(:client) { TumblrClient.new([credential], options) }

  before do
    allow(TumblrClient).to receive(:client_from_tumblr_api_credential).and_return(tumblr_api_double)
  end

  def make_post(overrides = {})
    {
      'id_string' => '1',
      'post_url' => 'https://example.tumblr.com/post/1',
      'reblog_key' => 'abc',
      'state' => 'published',
      'is_pinned' => false,
      'date' => '2024-01-01 00:00:00 GMT',
    }.merge(overrides)
  end

  def likes_page(posts, next_before = nil)
    response = {'liked_posts' => posts}
    response['_links'] = {'next' => {'query_params' => {'before' => next_before.to_s}}} if next_before
    response
  end

  describe '#call' do
    it 'yields each liked post to the block' do
      allow(tumblr_api_double).to receive(:likes).and_return(
        likes_page([make_post('id_string' => '1'), make_post('id_string' => '2')]),
      )

      yielded_ids = []
      Command::Base::IterateThroughLikes.new.call(options, config, client) { |p| yielded_ids << p.id }
      expect(yielded_ids).to eq(['1', '2'])
    end

    it 'stops when the response has no posts' do
      allow(tumblr_api_double).to receive(:likes).and_return({'liked_posts' => []})

      expect(tumblr_api_double).to receive(:likes).once
      Command::Base::IterateThroughLikes.new.call(options, config, client) { }
    end

    it 'paginates using the before cursor, not offset' do
      expect(tumblr_api_double).to receive(:likes).with(hash_excluding(:offset)).exactly(3).times.and_return(
        likes_page([make_post('id_string' => '1')], 999),
        likes_page([make_post('id_string' => '2')], 500),
        likes_page([make_post('id_string' => '3')]),
      )

      yielded_ids = []
      Command::Base::IterateThroughLikes.new.call(options, config, client) { |p| yielded_ids << p.id }
      expect(yielded_ids).to eq(['1', '2', '3'])
    end

    it 'requests the cursor from the previous page' do
      expect(tumblr_api_double).to receive(:likes).with({limit: 20}).ordered.and_return(
        likes_page([make_post('id_string' => '1')], 999),
      )
      expect(tumblr_api_double).to receive(:likes).with(hash_including(before: 999)).ordered.and_return(
        likes_page([]),
      )

      Command::Base::IterateThroughLikes.new.call(options, config, client) { }
    end

    it 'stops if the cursor does not advance' do
      expect(tumblr_api_double).to receive(:likes).twice.and_return(
        likes_page([make_post('id_string' => '1')], 999),
        likes_page([make_post('id_string' => '1')], 999),
      )

      yielded_ids = []
      Command::Base::IterateThroughLikes.new.call(options, config, client) { |p| yielded_ids << p.id }
      expect(yielded_ids).to eq(['1', '1'])
    end

    it 'starts the query at beginning_timestamp and skips likes made after it' do
      cutoff = Date.parse('2024-01-01').to_time.to_i
      options_with_ts = Options.new(command: Command::Command::ClearLikes, beginning_timestamp: cutoff)

      expect(tumblr_api_double).to receive(:likes).with(hash_including(before: cutoff)).once.and_return(
        likes_page([
          make_post('id_string' => '1', 'liked_timestamp' => cutoff + 100),
          make_post('id_string' => '2', 'liked_timestamp' => cutoff - 100),
          make_post('id_string' => '3'),
        ]),
      )

      yielded_ids = []
      Command::Base::IterateThroughLikes.new.call(options_with_ts, config, client) { |p| yielded_ids << p.id }
      expect(yielded_ids).to eq(['2'])
    end
  end

  describe '#should_skip_post?' do
    subject { Command::Base::IterateThroughLikes.new }

    let(:cutoff) { Date.parse('2024-01-01').to_time.to_i }
    let(:options_with_ts) { Options.new(command: Command::Command::ClearLikes, beginning_timestamp: cutoff) }

    it 'returns false when beginning_timestamp is not set' do
      expect(subject.should_skip_post?(options, Post.from_hash(make_post))).to be false
    end

    it 'returns true for a like made after beginning_timestamp' do
      post = Post.from_hash(make_post('liked_timestamp' => cutoff + 1))
      expect(subject.should_skip_post?(options_with_ts, post)).to be true
    end

    it 'returns false for a like made before beginning_timestamp, whatever the post date' do
      post = Post.from_hash(make_post('date' => '2030-01-01 00:00:00 GMT', 'liked_timestamp' => cutoff - 1))
      expect(subject.should_skip_post?(options_with_ts, post)).to be false
    end

    it 'skips when the like time is unknown' do
      expect(subject.should_skip_post?(options_with_ts, Post.from_hash(make_post))).to be true
    end
  end
end
