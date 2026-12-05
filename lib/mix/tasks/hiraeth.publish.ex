defmodule Mix.Tasks.Hiraeth.Publish do
  @moduledoc """
  Uploads an exported static site to the durable object store.

  Usage: mix hiraeth.publish [--dir artifacts/export-full] [--prefix site]
  """
  use Mix.Task

  alias Hiraeth.Covers.Store

  @shortdoc "Uploads a static export to the object store"

  @impl Mix.Task
  def run(args) do
    # Only the object-store client is needed here; booting the app would demand
    # a database connection, which the publishing machine may not have.
    {:ok, _} = Application.ensure_all_started(:req)
    configure_store_from_env()

    {opts, _, _} =
      OptionParser.parse(args, strict: [dir: :string, prefix: :string, limit: :integer])

    dir = Keyword.get(opts, :dir, "artifacts/export-full")
    prefix = Keyword.get(opts, :prefix, "site")
    limit = Keyword.get(opts, :limit, 0)

    unless Store.configured?() do
      Mix.raise("no durable store configured; set HIRAETH_COVER_STORE=s3 and R2_* variables")
    end

    files =
      dir
      |> Path.join("**/*")
      |> Path.wildcard()
      |> Enum.filter(&File.regular?/1)
      |> maybe_limit(limit)

    Mix.shell().info(
      "store adapter=#{inspect(Application.get_env(:hiraeth, Hiraeth.Covers.Store, [])[:adapter])} " <>
        "bucket=#{inspect(Application.get_env(:hiraeth, Hiraeth.Covers.Store, [])[:bucket])} files=#{length(files)}"
    )

    started = System.monotonic_time(:millisecond)

    summary =
      files
      |> Task.async_stream(&upload(&1, dir, prefix),
        max_concurrency: 1,
        timeout: 120_000,
        ordered: false
      )
      |> Enum.reduce(%{ok: 0, failed: 0}, fn
        {:ok, :ok}, acc ->
          %{acc | ok: acc.ok + 1}

        {:ok, {:error, path, reason}}, acc ->
          Mix.shell().error("failed #{path}: #{inspect(reason)}")
          %{acc | failed: acc.failed + 1}

        {:exit, reason}, acc ->
          Mix.shell().error("upload crashed: #{inspect(reason)}")
          %{acc | failed: acc.failed + 1}
      end)

    elapsed = System.monotonic_time(:millisecond) - started

    Mix.shell().info(
      "published #{summary.ok} objects (#{summary.failed} failed) to #{prefix}/ in #{elapsed}ms"
    )
  end

  defp configure_store_from_env do
    config = Application.get_env(:hiraeth, Hiraeth.Covers.Store, [])
    adapter = config[:adapter] || Hiraeth.Covers.Store.Local

    if adapter != Hiraeth.Covers.Store.S3 and System.get_env("R2_ENDPOINT") do
      Application.put_env(:hiraeth, Hiraeth.Covers.Store,
        adapter: Hiraeth.Covers.Store.S3,
        endpoint: System.get_env("R2_ENDPOINT"),
        bucket: System.get_env("R2_BUCKET"),
        access_key_id: System.get_env("R2_ACCESS_KEY_ID"),
        secret_access_key: System.get_env("R2_SECRET_ACCESS_KEY"),
        region: System.get_env("R2_REGION")
      )
    end
  end

  defp upload(path, dir, prefix) do
    key = Path.join(prefix, Path.relative_to(path, dir))
    body = File.read!(path)
    content_type = MIME.from_path(path)

    if System.get_env("HIRAETH_PUBLISH_DEBUG") == "1",
      do: Mix.shell().info("put #{key} #{byte_size(body)}B #{content_type}")

    case Store.put(key, body, content_type) do
      :ok ->
        # Trust nothing: a put that reports success but leaves no object is the
        # failure mode that silently ships an empty site.
        case Store.head(key) do
          {:ok, %{size: size}} when is_nil(size) or size == byte_size(body) -> :ok
          {:ok, %{size: size}} -> {:error, path, {:size_mismatch, size, byte_size(body)}}
          other -> {:error, path, {:missing_after_put, other}}
        end

      {:error, reason} ->
        {:error, path, reason}
    end
  end

  defp maybe_limit(files, 0), do: files
  defp maybe_limit(files, limit), do: Enum.take(files, limit)
end
