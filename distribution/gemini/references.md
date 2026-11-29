# Fetchira API profile

The bundle provides web search, URL reading, research and provider usage through APIs.
Keyless providers work without setup. Optional API keys come from the host environment.

The router selects an available provider and fails over when it cannot answer. Set
`provider` only when a particular backend is needed; that provider's quota still applies.
Call `usage` for its current options before choosing a provider-specific `mode` or `model`.
Do not guess supported values or tool parameters.

Use `topic`, `recency` and `domains` only as permitted by the listed tool schema.
Start research at standard depth. Deep research can consume a paid provider balance.
If a tool reports a pending result, preserve its returned continuation information and
follow its instructions; do not claim completion before receiving the result.

When no provider can answer, report the actual quota, configuration or upstream error.
Do not start an interactive setup or collect credentials in chat. A failed or empty
read does not verify a source; cite only URLs supported by successful results.
