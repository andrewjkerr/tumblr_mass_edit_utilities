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

  def liked(id, at)
    make_post('id_string' => id, 'liked_timestamp' => at)
  end

  def likes_page(posts, next_after = nil)
    response = {'liked_posts' => posts}
    response['_links'] = {'next' => {'query_params' => {'after' => next_after.to_s}}} if next_after
    response
  end

  def run(opts = options)
    yielded_ids = []
    Command::Base::IterateThroughLikes.new.call(opts, config, client) { |p| yielded_ids << p.id }
    yielded_ids
  end

  describe '#call' do
    it 'yields each liked post to the block' do
      allow(tumblr_api_double).to receive(:likes).and_return(likes_page([liked('1', 100), liked('2', 200)]))

      expect(run).to eq(['1', '2'])
    end

    it 'stops when the response has no posts' do
      expect(tumblr_api_double).to receive(:likes).once.and_return({'liked_posts' => []})

      expect(run).to eq([])
    end

    it 'asks for the oldest likes first, 20 at a time, without offset' do
      expect(tumblr_api_double).to receive(:likes).with({limit: 20, sort_order: 'asc'}).once.and_return(likes_page([]))

      run
    end

    it 'pages forward with the after cursor' do
      expect(tumblr_api_double).to receive(:likes).with({limit: 20, sort_order: 'asc'}).ordered.and_return(
        likes_page([liked('1', 100)], 100),
      )
      expect(tumblr_api_double).to receive(:likes).with({limit: 20, sort_order: 'asc', after: 100}).ordered.and_return(
        likes_page([liked('2', 200)], 200),
      )
      expect(tumblr_api_double).to receive(:likes).with({limit: 20, sort_order: 'asc', after: 200}).ordered.and_return(
        likes_page([liked('3', 300)]),
      )

      expect(run).to eq(['1', '2', '3'])
    end

    it 'stops if the cursor does not advance' do
      expect(tumblr_api_double).to receive(:likes).twice.and_return(
        likes_page([liked('1', 100)], 100),
        likes_page([liked('2', 200)], 100),
      )

      expect(run).to eq(['1', '2'])
    end

    it 'stops at the first like newer than beginning_timestamp without fetching more pages' do
      cutoff = 1_000
      options_with_ts = Options.new(command: Command::Command::ClearLikes, beginning_timestamp: cutoff)

      expect(tumblr_api_double).to receive(:likes).once.and_return(
        likes_page([liked('1', 900), liked('2', 1000), liked('3', 1001), liked('4', 1100)], 1100),
      )

      expect(run(options_with_ts)).to eq(['1', '2'])
    end

    it 'leaves likes with no timestamp alone when a start date is set' do
      options_with_ts = Options.new(command: Command::Command::ClearLikes, beginning_timestamp: 1_000)

      allow(tumblr_api_double).to receive(:likes).and_return(
        likes_page([make_post('id_string' => '1'), liked('2', 500)]),
      )

      expect(run(options_with_ts)).to eq(['2'])
    end

    it 'refuses to continue when likes come back newest-first' do
      allow(tumblr_api_double).to receive(:likes).and_return(likes_page([liked('1', 300), liked('2', 200)]))

      yielded = []
      expect do
        Command::Base::IterateThroughLikes.new.call(options, config, client) { |p| yielded << p.id }
      end.to raise_error(/no longer honouring sort_order=asc/)
      expect(yielded).to be_empty
    end
  end
end
