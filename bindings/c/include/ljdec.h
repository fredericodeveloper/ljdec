#ifndef LJDEC_H
#define LJDEC_H

#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>

/**
 * Options for [`ljdec_decompile`]; all flags default to false.
 * May be passed as NULL to use the defaults.
 */
typedef struct ljdec_options {
  bool ignore_debug_info;
  bool minimize_diffs;
  bool unrestricted_ascii;
} ljdec_options;

/**
 * Error details for a failed [`ljdec_decompile`] call. The four strings are
 * heap-allocated and must be released with [`ljdec_error_free`].
 */
typedef struct ljdec_error {
  char *message;
  char *file_path;
  char *function;
  char *source;
  uint32_t line;
} ljdec_error;

#ifdef __cplusplus
extern "C" {
#endif // __cplusplus

/**
 * Decompiles LuaJIT bytecode.
 *
 * `data`/`len` must reference `len` readable bytes. `options` may be NULL
 * (all defaults). Returns a NUL-terminated string owned by the caller
 * (release with [`ljdec_free`]), or NULL on failure — in which case
 * `*out_err` (when non-NULL) is filled (release with [`ljdec_error_free`]).
 *
 * With `unrestricted_ascii` the returned bytes may not be valid UTF-8.
 */
char *ljdec_decompile(const uint8_t *data,
                      uintptr_t len,
                      const struct ljdec_options *options,
                      struct ljdec_error *out_err);

/**
 * Releases a string returned by [`ljdec_decompile`]. NULL is ignored.
 */
void ljdec_free(char *s);

/**
 * Releases the strings inside an [`ljdec_error`] and zeroes the struct.
 */
void ljdec_error_free(struct ljdec_error *err);

#ifdef __cplusplus
}  // extern "C"
#endif  // __cplusplus

#endif  /* LJDEC_H */
