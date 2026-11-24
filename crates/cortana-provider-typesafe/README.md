# cortana-provider-typesafe

`TypeSafeModel` implements `cortana_core::Model` for TypeSafe System One choice questions. Pass a `TypeSafeConfig` to `TypeSafeModel::new` to set the endpoint, bearer key, model, and choice descriptions. The defaults use `jev-latest` at `https://api.typesafe.ai/v1/systemone` with the `continue` and `new` choices for topic classification.

The adapter sends message text as `state` and a nonblank system prompt as instructions for the choice. It emits the selected name as one text delta and returns it with the resolved model, confidence, probabilities, and token counts.

The client retries connection and timeout failures, HTTP 408 and 429, and server errors including TypeSafe's 529 overload response. The defaults allow two retries and use 30-second connect and 60-second read timeouts.

The HTTP client supports HTTP and SOCKS5 proxies through the standard `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, and `NO_PROXY` environment variables and their lowercase forms. Loopback endpoints (`localhost`, `127.0.0.0/8`, and `::1`) always connect directly.
