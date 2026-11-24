/* ferrite-text: the C library functions FreeType calls on bare metal
 * (ferrite_ftstdlib.h, FERRITE_BARE), beyond memcpy / memmove / memset /
 * memcmp, which Rust's compiler_builtins exports. Plain and small: FreeType
 * calls them rarely (names, tables), never per pixel. */

#include <stddef.h>
#include <limits.h>

void*
memchr( const void* s, int c, size_t n )
{
  const unsigned char* p = s;

  for ( ; n; n--, p++ )
    if ( *p == (unsigned char)c )
      return (void*)p;
  return 0;
}

size_t
strlen( const char* s )
{
  const char* p = s;

  while ( *p )
    p++;
  return (size_t)( p - s );
}

int
strncmp( const char* a, const char* b, size_t n )
{
  for ( ; n; n--, a++, b++ )
  {
    if ( *a != *b )
      return (unsigned char)*a - (unsigned char)*b;
    if ( !*a )
      break;
  }
  return 0;
}

int
strcmp( const char* a, const char* b )
{
  return strncmp( a, b, (size_t)-1 );
}

char*
strcpy( char* d, const char* s )
{
  char* r = d;

  while ( ( *d++ = *s++ ) )
    ;
  return r;
}

char*
strncpy( char* d, const char* s, size_t n )
{
  size_t i = 0;

  for ( ; i < n && s[i]; i++ )
    d[i] = s[i];
  for ( ; i < n; i++ )
    d[i] = 0;
  return d;
}

char*
strcat( char* d, const char* s )
{
  strcpy( d + strlen( d ), s );
  return d;
}

char*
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

char*
strstr( const char* h, const char* n )
{
  size_t len = strlen( n );

  for ( ; *h; h++ )
    if ( !strncmp( h, n, len ) )
      return (char*)h;
  return len ? 0 : (char*)h;
}

/* insertion sort: FreeType sorts a few table entries */
void
qsort( void* base, size_t n, size_t size, int (*cmp)( const void*, const void* ) )
{
  unsigned char* a = base;
  size_t         i, j, k;

  for ( i = 1; i < n; i++ )
    for ( j = i; j > 0 && cmp( a + ( j - 1 ) * size, a + j * size ) > 0; j-- )
      for ( k = 0; k < size; k++ )
      {
        unsigned char t = a[( j - 1 ) * size + k];

        a[( j - 1 ) * size + k] = a[j * size + k];
        a[j * size + k]         = t;
      }
}

long
strtol( const char* s, char** end, int base )
{
  long sign = 1, v = 0;

  while ( *s == ' ' || *s == '\t' )
    s++;
  if ( *s == '-' || *s == '+' )
    sign = *s++ == '-' ? -1 : 1;
  if ( base == 0 )
    base = 10;
  for ( ;; s++ )
  {
    int d = *s >= '0' && *s <= '9' ? *s - '0'
          : *s >= 'a' && *s <= 'z' ? *s - 'a' + 10
          : *s >= 'A' && *s <= 'Z' ? *s - 'A' + 10
          : 99;

    if ( d >= base )
      break;
    v = v * base + d;
  }
  if ( end )
    *end = (char*)s;
  return sign * v;
}
