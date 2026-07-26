# Security

Please do not include API keys, access tokens, private transcripts, or other
sensitive data in issues or pull requests.

The `codex-thread-title` runtime stores title state and clipped conversation context
locally under `PLUGIN_DATA`, partitioned by `CODEX_HOME`, working directory, and
runtime id. When model summaries are enabled, the configured dialogue excerpt
is sent to the configured Responses-compatible provider. The runtime reads the
API key from an environment variable and never writes it to its config or log.

For a suspected vulnerability, open a private GitHub security advisory rather
than publishing an exploit in a public issue.
