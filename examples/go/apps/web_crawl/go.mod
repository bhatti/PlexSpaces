module github.com/bhatti/PlexSpaces/examples/go/apps/web_crawl

go 1.25.0

require github.com/bhatti/PlexSpaces/sdks/go v0.1.3

require (
	buf.build/gen/go/bufbuild/protovalidate/protocolbuffers/go v1.36.11-20260209202127-80ab13bee0bf.1 // indirect
	github.com/coder/websocket v1.8.15 // indirect
	github.com/grpc-ecosystem/grpc-gateway/v2 v2.28.0 // indirect
	google.golang.org/genproto/googleapis/api v0.0.0-20260316172706-e463d84ca32d // indirect
	google.golang.org/protobuf v1.36.11 // indirect
)

// TODO: Remove replace directive after publishing SDK v0.1.4 with stateEnvelope/routerStateEnvelope fixes.
// Published usage: require github.com/bhatti/PlexSpaces/sdks/go v0.1.4
replace github.com/bhatti/PlexSpaces/sdks/go => ../../../../sdks/go
