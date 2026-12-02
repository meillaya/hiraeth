defmodule Hiraeth.TestCoverStore do
  @moduledoc false
  @behaviour Hiraeth.Covers.Store

  def put(key, body, content_type) do
    Agent.update(:cover_store_spy, &[{key, byte_size(body), content_type} | &1])
    :ok
  end

  def get(_key), do: :missing
  def head(_key), do: :missing
  def delete(_key), do: :ok
  def configured?, do: true
end

defmodule Hiraeth.Ingestion.CoverPipelineUploadTest do
  use ExUnit.Case, async: false

  alias Hiraeth.Ingestion.CoverPipeline

  @url "https://covers.example.test/publish-me.jpg"

  setup do
    start_supervised!(%{
      id: :cover_store_spy,
      start: {Agent, :start_link, [fn -> [] end, [name: :cover_store_spy]]}
    })

    previous = Application.get_env(:hiraeth, Hiraeth.Covers.Store)
    Application.put_env(:hiraeth, Hiraeth.Covers.Store, adapter: Hiraeth.TestCoverStore)

    on_exit(fn ->
      Application.put_env(:hiraeth, Hiraeth.Covers.Store, previous || [])
      Enum.each(fixture_cache_paths(), &File.rm/1)
    end)

    :ok
  end

  test "a cached cover is published to the durable store with its thumbnail" do
    cover = %{
      source_url: @url,
      provider: "fixture-covers",
      rights_basis: "local_cache_permitted",
      attribution_text: "Publish fixture"
    }

    config = %{
      max_concurrency: 1,
      req_options: [plug: &plug/1],
      thumbnailer: fn _source, thumbnail_path ->
        File.write!(thumbnail_path, "fake thumbnail bytes")
        {:ok, thumbnail_path}
      end
    }

    assert {:ok, _paths} = CoverPipeline.download_and_cache!([cover], config)

    written = Agent.get(:cover_store_spy, & &1)
    keys = Enum.map(written, fn {key, _size, _type} -> key end)

    assert length(written) == 2
    assert Enum.any?(keys, &String.ends_with?(&1, "-thumb.jpg"))
    assert Enum.any?(keys, &(not String.ends_with?(&1, "-thumb.jpg")))
    assert Enum.all?(written, fn {_key, size, _type} -> size > 0 end)
  end

  defp plug(conn) do
    conn
    |> Plug.Conn.put_resp_content_type("image/jpeg")
    |> Plug.Conn.resp(200, <<0xFF, 0xD8, 0xFF, 0xE0, "fixture-jpeg-raster-bytes", 0xFF, 0xD9>>)
  end

  defp fixture_cache_paths do
    root = Path.expand("priv/static/covers/cache")
    hash = :crypto.hash(:sha256, @url) |> Base.encode16(case: :lower)
    [Path.join(root, "#{hash}.jpg"), Path.join(root, "#{hash}-thumb.jpg")]
  end
end
