# cortana-provider-openai

`OpenAiModel` is a `cortana_core::Model` for streaming Chat Completions endpoints. Pass an explicit `OpenAiConfig` with your model name and override the API root, optional bearer key, or top-level request fields as needed.

The HTTP client supports HTTP and SOCKS5 proxies through the standard `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, and `NO_PROXY` environment variables and their lowercase forms. Loopback endpoints (`localhost`, `127.0.0.0/8`, and `::1`) always connect directly.

The adapter streams visible text and reasoning, assembles parallel calls by index, and captures token usage when supplied. Set `echo_reasoning` for endpoints that require assistant reasoning in later requests. `max_retries` defaults to two retries before the response body begins. The connect and idle read defaults are 30 and 300 seconds.

The adapter uses the [OpenAI Chat Completions protocol](https://developers.openai.com/api/reference/resources/chat).
