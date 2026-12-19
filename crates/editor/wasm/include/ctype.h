// The libc headers that tree-sitter-language ships for wasm32-unknown-unknown leave out
// isdigit, which the shell grammar's scanner calls. This adds it in front of them.
#ifndef KUBESLOP_WASM_CTYPE_H_
#define KUBESLOP_WASM_CTYPE_H_

#include_next <ctype.h>

static inline int isdigit(int c) {
  return c >= '0' && c <= '9';
}

#endif // KUBESLOP_WASM_CTYPE_H_
