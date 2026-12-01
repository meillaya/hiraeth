defmodule Hiraeth.Ingestion.ProviderManifest do
  @moduledoc """
  Defines the ProviderManifest struct and loads/validates provider config manifests
  from JSON files in `priv/catalog_sources/provider_manifests/`.
  """

  alias Hiraeth.Ingestion.ManifestValidator

  defstruct [
    :provider,
    :name,
    :source_mode,
    :source_urls,
    :source_hosts,
    :cover_hosts,
    :api,
    :spider,
    :rate_limit,
    :detail_enrichment,
    :cover_source,
    :expected_record_count,
    :permission_basis,
    :takedown_contact,
    :excluded_content,
    :cover_cache_policy,
    :not_legal_advice,
    :manifest_path,
    cadence_hours: 24
  ]

  @doc """
  Returns the default directory for provider manifest JSON files.

  Resolved at call time, not compile time: a release puts `priv/` under
  `lib/hiraeth-<vsn>/`, so a compiled-in build path would miss the manifests
  and the scheduler would never see a dispatchable source.
  """
  def default_dir, do: Application.app_dir(:hiraeth, "priv/catalog_sources/provider_manifests")

  @doc """
  Loads a provider manifest JSON file, validates it, and returns a `%ProviderManifest{}` struct.

  Raises on file read errors, JSON decode errors, or validation failures.
  """
  def load!(file_path) do
    file_path = resolve(file_path)
    body = File.read!(file_path)

    decoded =
      case Jason.decode(body) do
        {:ok, decoded} -> decoded
        {:error, error} -> raise "invalid JSON in #{file_path}: #{inspect(error)}"
      end

    atomized = atomize(decoded)

    case ManifestValidator.validate(atomized) do
      {:ok, _manifest} ->
        struct!(__MODULE__, Map.put(atomized, :manifest_path, file_path))

      {:error, findings} ->
        reasons = Enum.map_join(findings, "\n", &"  - #{&1.reason}")
        raise "manifest validation failed for #{file_path}:\n#{reasons}"
    end
  end

  @doc """
  Resolves a manifest path recorded against the app's priv directory.

  Provider sources store the manifest location as `priv/catalog_sources/...`
  so the value survives a release. Reading it needs the app directory, which
  differs between a build tree and `lib/hiraeth-<vsn>/priv` in a release.
  """
  @spec resolve(String.t() | nil) :: String.t() | nil
  def resolve(path) when is_binary(path) do
    if Path.type(path) == :absolute, do: path, else: Application.app_dir(:hiraeth, path)
  end

  def resolve(_path), do: nil

  @doc """
  Returns the checked-in manifest path for a loaded manifest.

  The path is stored on the struct at load time. A manifest built in memory
  falls back to the canonical filename under `default_dir/0`.
  """
  def manifest_path(%__MODULE__{manifest_path: path}) when is_binary(path) and path != "" do
    path
  end

  def manifest_path(%__MODULE__{provider: provider}) do
    Path.join(["priv", "catalog_sources", "provider_manifests", "#{provider}.json"])
  end

  @doc """
  Returns the effective source_mode for a manifest.

  Rules:
  - explicit source_mode: "api" -> "api"
  - explicit source_mode: "scrape" -> "scrape"
  - absent + spider config present -> "scrape"
  - absent + only api config present -> "api"
  - otherwise -> {:error, "source_mode is required"}
  """
  def effective_source_mode(manifest) when is_map(manifest) do
    mode = get_field(manifest, :source_mode)
    api = get_field(manifest, :api) || %{}
    spider = get_field(manifest, :spider) || %{}

    explicit_mode(mode) || implied_mode(spider, api) || {:error, "source_mode is required"}
  end

  defp explicit_mode(mode) do
    cond do
      not present?(mode) -> nil
      mode == "api" -> "api"
      mode == "scrape" -> "scrape"
      true -> {:error, "source_mode must be \"api\" or \"scrape\""}
    end
  end

  defp implied_mode(%{} = spider, %{} = api) do
    cond do
      spider != %{} -> "scrape"
      api != %{} -> "api"
      true -> nil
    end
  end

  # --- Atomize helpers (mirror Dataset.atomize pattern) ---

  @known_keys ~w(
    provider name source_mode source_urls source_hosts cover_hosts cadence_hours
    api spider rate_limit detail_enrichment expected_record_count permission_basis
    takedown_contact excluded_content cover_cache_policy not_legal_advice
    type endpoint auth allowed_vendors collection_path vendor_as_author post_type taxonomy include_imprints exclude_imprints fetch_detail_pages detail_path_prefixes source_handle_patterns host path_prefix handle_pattern module start_urls selectors use_stealthy_fetcher
    max_concurrency min_delay_ms max_bytes cover_source match
    method key_env book title author
  )
  @known_atoms Map.new(@known_keys, &{&1, String.to_atom(&1)})

  defp atomize(map) when is_map(map) do
    Map.new(map, fn {key, value} -> {atom_key(key), atomize(value)} end)
  end

  defp atomize(list) when is_list(list), do: Enum.map(list, &atomize/1)
  defp atomize(value), do: value

  defp atom_key(key) when is_atom(key), do: key

  defp atom_key(key) when is_binary(key) do
    Map.get(@known_atoms, key, key)
  end

  defp get_field(manifest, key) when is_atom(key) do
    Map.get(manifest, key) || Map.get(manifest, to_string(key))
  end

  defp present?(value), do: is_binary(value) and String.trim(value) != ""
end
