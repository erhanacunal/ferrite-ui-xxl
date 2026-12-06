/* ferrite-sqlite: the C library functions SQLite calls on bare metal
 * (FERRITE_BARE), beyond memcpy / memmove / memset / memcmp, which Rust's
 * compiler_builtins exports. Weak: ferrite-text's ferrite_libc.c has some
 * of them too, and one of each is kept. The math functions are
 * `ferrite_sqlite_<name>`, Rust's libm (src/bare.rs). */

#include <stddef.h>

__attribute__(( weak )) void*
memchr( const void* s, int c, size_t n )
{
  const unsigned char* p = s;

  for ( ; n; n--, p++ )
    if ( *p == (unsigned char)c )
      return (void*)p;
  return 0;
}

__attribute__(( weak )) size_t
strlen( const char* s )
{
  const char* p = s;

  while ( *p )
    p++;
  return (size_t)( p - s );
}

__attribute__(( weak )) int
strcmp( const char* a, const char* b )
{
  while ( *a && *a == *b )
    a++, b++;
  return (unsigned char)*a - (unsigned char)*b;
}

__attribute__(( weak )) int
strncmp( const char* a, const char* b, size_t n )
{
  for ( ; n; n--, a++, b++ )
  {
    if ( *a != *b )
      return (unsigned char)*a - (unsigned char)*b;
    if ( !*a )
      return 0;
  }
  return 0;
}

__attribute__(( weak )) char*
strchr( const char* s, int c )
{
  for ( ;; s++ )
  {
    if ( *s == (char)c )
      return (char*)s;
    if ( !*s )
      return 0;
  }
}

__attribute__(( weak )) char*
strrchr( const char* s, int c )
{
  const char* last = 0;

  for ( ;; s++ )
  {
    if ( *s == (char)c )
      last = s;
    if ( !*s )
      return (char*)last;
  }
}

__attribute__(( weak )) size_t
strspn( const char* s, const char* accept )
{
  size_t n = 0;

  while ( s[n] && strchr( accept, s[n] ) )
    n++;
  return n;
}

__attribute__(( weak )) size_t
strcspn( const char* s, const char* reject )
{
  size_t n = 0;

  while ( s[n] && !strchr( reject, s[n] ) )
    n++;
  return n;
}
