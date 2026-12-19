# typed: false
require 'spec_helper'

RSpec.describe Command::ClearLikes do
  let(:credential) do
    TumblrApiCredential.new(
      consumer_key: 'k', consumer_secret: 's',
      oauth_token: 't', oauth_token_secret: 'ts',
    )
  end
  let(:config) { Config.new(tumblr_blog_url: 'example.tumblr.com', tumblr_api_credentials: [credential]) }
  let(:tumblr_api_double) do
    Tumblr::Client.new(consumer_key: 'k', consumer_secret: 's', oauth_token: 't', oauth_token_secret: 'ts')
  end

  let(:liked_post) do
    {
      'id_string' => '1', 'post_url' => 'https://example.tumblr.com/post/1', 'reblog_key' => 'abc',
      'state' => 'published', 'is_pinned' => false, 'date' => '2024-01-01 00:00:00 GMT',
    }
  end

  before do
    allow(TumblrClient).to receive(:client_from_tumblr_api_credential).and_return(tumblr_api_double)
    allow(tumblr_api_double).to receive(:likes).and_return({'liked_posts' => [liked_post]}, {'liked_posts' => []})
  end

  it 'unlikes each liked post' do
    options = Options.new(command: Command::Command::ClearLikes)
    client = TumblrClient.new([credential], options)

    expect(tumblr_api_double).to receive(:unlike).with('1', 'abc').once.and_return({})
    Command::ClearLikes.call(options, config, client)
  end

  it 'does not unlike anything on a dry run' do
    options = Options.new(command: Command::Command::ClearLikes, dry_run: true)
    client = TumblrClient.new([credential], options)

    expect(tumblr_api_double).not_to receive(:unlike)
    expect { Command::ClearLikes.call(options, config, client) }.to output(/\[dry run\] Would unlike 1/).to_stdout
  end
end
