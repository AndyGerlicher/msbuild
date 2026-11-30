/* C ABI for the native MSBuild static graph parser (msbuild_static_graph). */
#ifndef MSBUILD_STATIC_GRAPH_H
#define MSBUILD_STATIC_GRAPH_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Version of the JSON request/response contract. */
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

/* Sessions: build the graph and keep every node's evaluation alive so hosts can query evaluated data lazily (for
 * example to run MSBuild Prediction predictors without MSBuild ProjectInstances).
 *
 * msbuild_graph_session_create builds the graph like msbuild_graph_build_ex, stores the GraphResponse JSON in
 * *response (free with msbuild_graph_free_string), and returns a session handle, or NULL if the graph failed (see the
 * response's "error"). The resolver is only used during this call.
 *
 * msbuild_graph_session_query takes a JSON query {"op", "node", "itemType", "value"} and returns JSON (free with
 * msbuild_graph_free_string); errors are returned as {"error": {...}}. Thread-safe. Ops:
 *   project    properties (unescaped), importPaths, defaultTargets, initialTargets, and targets
 *              (value "noTargets" omits the targets, which are large for SDK projects)
 *   target     {"target": <target or null>} for the target named by value
 *   targets    all targets (value "headers" omits their tasks)
 *   items      final items of itemType: include, definingFile, recursiveDir, metadata (evaluated lazily, cached)
 *   expand     ProjectInstance.ExpandString(value) -> {"value": string}
 *   condition  ProjectInstance.EvaluateCondition(value) -> {"value": bool}
 *   stats      session diagnostics (query counts, timings)
 *
 * msbuild_graph_session_free releases a session; it must not be in use by concurrent queries. */
void* msbuild_graph_session_create(const char* request_json, msbuild_graph_sdk_resolver resolver, void* context, char** response);

char* msbuild_graph_session_query(const void* session, const char* query_json);

void msbuild_graph_session_free(void* session);

#ifdef __cplusplus
}
#endif

#endif
