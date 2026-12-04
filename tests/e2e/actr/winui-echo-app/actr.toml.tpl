# actr.toml - EchoApp linked runtime configuration (Windows, actr-cabi)
#
# EchoApp uses linked mode through the actr-cabi workload and does not use
# `actr build`. This template is rendered by run.sh with the per-run realm
# and ports, then read directly as runtime configuration by the C# host's
# ActrCabiNode.FromConfig.
#
# The actr type is declared in manifest.toml (actrium/EchoApp@0.1.0).

[signaling]
url = "ws://__HOST__:__HTTP_PORT__/signaling/ws"

[issuer_endpoint]
url = "http://__HOST__:__HTTP_PORT__/issuer"

[deployment]
realm = "__REALM__"
realm_client_key = "__REALM_CLIENT_KEY__"

[discovery]
visible = true

[hyper.trust]
# This runner publishes packages to the local E2E Loran instance only.
kind = "dev_only"

[observability]
filter_level = "info"
tracing_enabled = false
tracing_endpoint = "http://localhost:4317"
tracing_service_name = "echo-app-winui"

[webrtc]
# The E2E server and the interactive WinUI client share one Windows host but
# run in different sessions. Relay avoids Windows rejecting cross-session host
# candidates from its virtual adapters.
force_relay = true
stun_urls = ["stun:__ICE_HOST__:__ICE_PORT__"]
turn_urls = ["turn:__ICE_HOST__:__ICE_PORT__"]

[acl]

[[acl.rules]]
permission = "allow"
type = "actrium/EchoService@1.0.0"
