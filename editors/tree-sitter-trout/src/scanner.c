#include "tree_sitter/parser.h"

enum TokenType {
  SAME_LINE_AT,
  SAME_LINE_LBRACKET,
};

void *tree_sitter_trout_external_scanner_create(void) { return NULL; }
void tree_sitter_trout_external_scanner_destroy(void *p) { (void)p; }
unsigned tree_sitter_trout_external_scanner_serialize(void *p, char *buf) {
  (void)p;
  (void)buf;
  return 0;
}
void tree_sitter_trout_external_scanner_deserialize(void *p, const char *buf, unsigned n) {
  (void)p;
  (void)buf;
  (void)n;
}

bool tree_sitter_trout_external_scanner_scan(
  void *payload,
  TSLexer *lexer,
  const bool *valid_symbols
) {
  (void)payload;
  if (!valid_symbols[SAME_LINE_AT] && !valid_symbols[SAME_LINE_LBRACKET]) {
    return false;
  }

  // Advance across horizontal whitespace only (never cross a newline)
  while (lexer->lookahead == ' ' || lexer->lookahead == '\t') {
    lexer->advance(lexer, true);
  }

  if (valid_symbols[SAME_LINE_AT] && lexer->lookahead == '@') {
    lexer->advance(lexer, false);
    lexer->result_symbol = SAME_LINE_AT;
    return true;
  }

  if (valid_symbols[SAME_LINE_LBRACKET] && lexer->lookahead == '[') {
    lexer->advance(lexer, false);
    lexer->result_symbol = SAME_LINE_LBRACKET;
    return true;
  }

  return false;
}
