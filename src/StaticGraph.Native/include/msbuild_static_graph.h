/* C ABI for the native MSBuild static graph parser (msbuild_static_graph). */
#ifndef MSBUILD_STATIC_GRAPH_H
#define MSBUILD_STATIC_GRAPH_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Version of the C ABI and its JSON/protobuf contracts. 2: protobuf sessions and msbuild_graph_build_pb. */
uint32_t msbuild_graph_abi_version(void);

/* Builds a project graph. `request_json` is a UTF-8 JSON GraphRequest; returns a UTF-8 JSON GraphResponse that
 * must be released with msbuild_graph_free_string. Failures are reported in the response's "error" field
 * (kind: Unsupported | InvalidProject | CircularDependency | InvalidRequest | Internal). "Unsupported" means the
 * project uses a construct the native evaluator doesn't implement yet; callers should fall back to MSBuild. */
char* msbuild_graph_build(const char* request_json);

/* Host SDK resolver: return NULL if not resolved (native resolvers are tried next), "" for "resolved, no imports",
 * or ';'-separated SDK directories. The returned string is host-owned and must remain valid until
 * msbuild_graph_build_ex returns. May be called concurrently from multiple threads. */
typedef const char* (*msbuild_graph_sdk_resolver)(void* context, const char* sdk_name, const char* sdk_version, const char* project_directory);

char* msbuild_graph_build_ex(const char* request_json, msbuild_graph_sdk_resolver resolver, void* context);

void msbuild_graph_free_string(char* s);

/* Protobuf entry points. Messages are defined in proto/static_graph.proto; buffers returned by the library must be
 * released with msbuild_graph_free_bytes(buffer, length).
 *
 * msbuild_graph_build_pb: GraphRequest -> GraphResponse, like msbuild_graph_build_ex. */
uint8_t* msbuild_graph_build_pb(const uint8_t* request, size_t request_len, msbuild_graph_sdk_resolver resolver, void* context, size_t* response_len);

/* Sessions: build the graph and keep every node's evaluation alive so hosts can query evaluated data lazily (for
 * example to run MSBuild Prediction predictors without MSBuild ProjectInstances).
 *
 * msbuild_graph_session_create builds the graph from a GraphRequest, stores the encoded GraphResponse in
 * *response/*response_len, and returns a session handle, or NULL if the graph failed (see GraphResponse.error). The
 * resolver is only used during this call.
 *
 * msbuild_graph_session_query answers an encoded Query with an encoded QueryResponse (see QueryKind for the
 * supported queries; errors are returned in QueryResponse.error). Thread-safe.
 *
 * msbuild_graph_session_free releases a session; it must not be in use by concurrent queries. */
void* msbuild_graph_session_create(const uint8_t* request, size_t request_len, msbuild_graph_sdk_resolver resolver, void* context, uint8_t** response, size_t* response_len);

uint8_t* msbuild_graph_session_query(const void* session, const uint8_t* query, size_t query_len, size_t* response_len);

void msbuild_graph_free_bytes(uint8_t* buffer, size_t length);
void msbuild_graph_session_free(void* session);

#ifdef __cplusplus
}
#endif

#endif
