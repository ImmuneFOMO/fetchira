# Fetchira

Web search, page reading and deep research across configured providers.

Build the API-only stdio image from the repository root:

```sh
docker build -f Dockerfile.api -t fetchira-api:0.1.27 .
docker run --rm -i -e FETCHIRA_DISABLE=chatgpt_web,gemini_web,grok_web,create_image fetchira-api:0.1.27
```

The catalog recipe resolves release tag v0.1.27. Before an upstream submission, resolve that tag to a commit and replace source.branch with source.commit. The Dockerfile is supplied separately; do not substitute the browser-enabled Dockerfile. No tools.json is needed because tools/list works without credentials. Run the upstream catalog build and tools discovery before submitting. Docker builds and Store publication require owner action.
