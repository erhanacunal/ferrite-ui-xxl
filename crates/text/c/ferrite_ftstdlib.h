/* ferrite-text: FreeType's standard library (FT_CONFIG_STANDARD_LIBRARY_H).
 *
 * On a host: upstream's ftstdlib.h (the C library). Bare metal (the board,
 * FERRITE_BARE): the few functions FreeType calls, from ferrite_libc.c (and
 * memcpy & co. from Rust's compiler_builtins); setjmp / longjmp are gcc's
 * builtins, which need no library; no files, no environment, no heap of
 * the C library's (memory comes from Rust: ftsystem.c). */

#ifndef FERRITE_FTSTDLIB_H_
#define FERRITE_FTSTDLIB_H_

#ifndef FERRITE_BARE

#include <freetype/config/ftstdlib.h>

#else

#include <stddef.h>
#include <limits.h>

#define ft_ptrdiff_t  ptrdiff_t

#define FT_CHAR_BIT    CHAR_BIT
#define FT_USHORT_MAX  USHRT_MAX
#define FT_INT_MAX     INT_MAX
#define FT_INT_MIN     INT_MIN
#define FT_UINT_MAX    UINT_MAX
#define FT_LONG_MIN    LONG_MIN
#define FT_LONG_MAX    LONG_MAX
#define FT_ULONG_MAX   ULONG_MAX
#ifdef LLONG_MAX
#define FT_LLONG_MAX   LLONG_MAX
#endif
#ifdef LLONG_MIN
#define FT_LLONG_MIN   LLONG_MIN
#endif
#ifdef ULLONG_MAX
#define FT_ULLONG_MAX  ULLONG_MAX
#endif

void*  memchr( const void* s, int c, size_t n );
int    memcmp( const void* a, const void* b, size_t n );
void*  memcpy( void* d, const void* s, size_t n );
void*  memmove( void* d, const void* s, size_t n );
void*  memset( void* d, int c, size_t n );
char*  strcat( char* d, const char* s );
int    strcmp( const char* a, const char* b );
char*  strcpy( char* d, const char* s );
size_t strlen( const char* s );
int    strncmp( const char* a, const char* b, size_t n );
char*  strncpy( char* d, const char* s, size_t n );
char*  strrchr( const char* s, int c );
char*  strstr( const char* h, const char* n );
void   qsort( void* base, size_t n, size_t size, int (*cmp)( const void*, const void* ) );
long   strtol( const char* s, char** end, int base );

#define ft_memchr   memchr
#define ft_memcmp   memcmp
#define ft_memcpy   memcpy
#define ft_memmove  memmove
#define ft_memset   memset
#define ft_strcat   strcat
#define ft_strcmp   strcmp
#define ft_strcpy   strcpy
#define ft_strlen   strlen
#define ft_strncmp  strncmp
#define ft_strncpy  strncpy
#define ft_strrchr  strrchr
#define ft_strstr   strstr
#define ft_qsort    qsort
#define ft_strtol   strtol
#define ft_getenv( name )  ( (char*)0 )

/* no files: ftsystem.c opens none */
#define FT_FILE      void
#define ft_fclose( f )            0
#define ft_fopen( name, mode )    ( (void*)0 )
#define ft_fread( p, s, n, f )    0
#define ft_fseek( f, o, w )       ( -1 )
#define ft_ftell( f )             0L
#define ft_snprintf( b, n, ... )  ( ( n ) > 0 ? ( ( b )[0] = 0 ) : 0 )

/* never called: memory is Rust's (ftsystem.c) */
#define ft_scalloc( n, s )    ( (void*)0 )
#define ft_sfree( p )         ( (void)0 )
#define ft_smalloc( s )       ( (void*)0 )
#define ft_srealloc( p, s )   ( (void*)0 )

typedef void*  ferrite_jmp_buf[5];
#define ft_jmp_buf           ferrite_jmp_buf
#define ft_longjmp( b, v )   __builtin_longjmp( (void**)( b ), 1 )
#define ft_setjmp( b )       __builtin_setjmp( (void**)&( b ) )

#include <stdarg.h>

#endif /* FERRITE_BARE */

#endif /* FERRITE_FTSTDLIB_H_ */
