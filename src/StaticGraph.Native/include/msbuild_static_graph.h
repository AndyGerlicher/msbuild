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

#ifdef __cplusplus
}
#endif

#endif
