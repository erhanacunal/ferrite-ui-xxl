/* ferrite-sqlite: what SQLite (vendor/sqlite, built with SQLITE_OS_OTHER)
 * needs of the system, the same on the board and on a host:
 *
 *  - memory: Rust's allocator (`ferrite_sqlite_alloc` / `_realloc` /
 *    `_dealloc`), each
 *    block's size in the 8 bytes before it;
 *  - the default VFS, "ferrite": a database and its rollback journal are
 *    files of a store Rust has (an app's own files), read and written a
 *    part at a time (`ferrite_sqlite_file_*`, by a number Rust gives each
 *    open file; locks between connections Rust's too); temporary files are
 *    in memory (SQLITE_TEMP_STORE=3, statement journals never spilled), so
 *    xOpen is never asked for one. It gives the time
 *    (`ferrite_sqlite_now_ms`: Unix milliseconds) and randomness
 *    (`ferrite_sqlite_random`);
 *  - localtime_r: the date functions' 'localtime' / 'utc', by the zone
 *    Rust gives (`ferrite_sqlite_zone_s`: seconds east of UTC);
 *  - the few calls Rust makes that are macros or variadic in C.
 */

#include <string.h>
#include <time.h>

#include "sqlite3.h"

extern void* ferrite_sqlite_alloc( unsigned int size );
extern void  ferrite_sqlite_dealloc( void* p, unsigned int size );
extern void* ferrite_sqlite_realloc( void* p, unsigned int size, unsigned int new_size );
extern long long ferrite_sqlite_now_ms( void );
extern int   ferrite_sqlite_zone_s( void );
extern void  ferrite_sqlite_random( void* out, int n );

/* the files, Rust's (src/lib.rs, "the VFS"): by the number open gives */
extern unsigned int  ferrite_sqlite_file_open( const char* name, int flags );
extern void          ferrite_sqlite_file_close( unsigned int id );
extern int           ferrite_sqlite_file_read( unsigned int id, void* buf, int n, sqlite3_int64 at );
extern int           ferrite_sqlite_file_write( unsigned int id, const void* buf, int n, sqlite3_int64 at );
extern int           ferrite_sqlite_file_truncate( unsigned int id, sqlite3_int64 size );
extern int           ferrite_sqlite_file_sync( unsigned int id );
extern sqlite3_int64 ferrite_sqlite_file_size( unsigned int id );
extern int           ferrite_sqlite_file_lock( unsigned int id, int level );
extern void          ferrite_sqlite_file_unlock( unsigned int id, int level );
extern int           ferrite_sqlite_file_reserved( unsigned int id );
extern int           ferrite_sqlite_file_delete( const char* name );
extern int           ferrite_sqlite_file_exists( const char* name );

/* memory ---------------------------------------------------------------- */

static void*
mem_malloc( int n )
{
  unsigned char* p;

  if ( n <= 0 || n > 0x7fffff00 - 8 )
    return 0;
  p = ferrite_sqlite_alloc( (unsigned int)n + 8 );
  if ( !p )
    return 0;
  *(unsigned int*)p = (unsigned int)n;
  return p + 8;
}

static int
mem_size( void* q )
{
  return q ? (int)*(unsigned int*)( (unsigned char*)q - 8 ) : 0;
}

static void
mem_free( void* q )
{
  if ( q )
    ferrite_sqlite_dealloc( (unsigned char*)q - 8, (unsigned int)mem_size( q ) + 8 );
}

static void*
mem_realloc( void* q, int n )
{
  unsigned char* p;
  int            old;

  if ( !q )
    return mem_malloc( n );
  if ( n <= 0 || n > 0x7fffff00 - 8 )
    return 0;
  old = mem_size( q );
  p   = ferrite_sqlite_realloc( (unsigned char*)q - 8, (unsigned int)old + 8, (unsigned int)n + 8 );
  if ( !p )
    return 0;
  *(unsigned int*)p = (unsigned int)n;
  return p + 8;
}

static int
mem_roundup( int n )
{
  return ( n + 7 ) & ~7;
}

static int
mem_init( void* unused )
{
  (void)unused;
  return SQLITE_OK;
}

static void
mem_shutdown( void* unused )
{
  (void)unused;
}

static const sqlite3_mem_methods mem_methods = {
  mem_malloc, mem_free, mem_realloc, mem_size, mem_roundup, mem_init, mem_shutdown, 0
};

/* the VFS --------------------------------------------------------------- */

/* A file: Rust's number for it (`ferrite_sqlite_file_*`). */
typedef struct
{
  sqlite3_file base;
  unsigned int id;
} File;

static int
file_close( sqlite3_file* f )
{
  ferrite_sqlite_file_close( ( (File*)f )->id );
  return SQLITE_OK;
}

static int
file_read( sqlite3_file* f, void* buf, int n, sqlite3_int64 at )
{
  int got = ferrite_sqlite_file_read( ( (File*)f )->id, buf, n, at );

  if ( got < 0 )
    return SQLITE_IOERR_READ;
  if ( got < n )
  {
    /* what isn't there reads as zeros, as SQLite asks */
    memset( (unsigned char*)buf + got, 0, (size_t)( n - got ) );
    return SQLITE_IOERR_SHORT_READ;
  }
  return SQLITE_OK;
}

static int
file_write( sqlite3_file* f, const void* buf, int n, sqlite3_int64 at )
{
  return ferrite_sqlite_file_write( ( (File*)f )->id, buf, n, at ) ? SQLITE_OK : SQLITE_IOERR_WRITE;
}

static int
file_truncate( sqlite3_file* f, sqlite3_int64 size )
{
  return ferrite_sqlite_file_truncate( ( (File*)f )->id, size ) ? SQLITE_OK : SQLITE_IOERR_TRUNCATE;
}

static int
file_sync( sqlite3_file* f, int flags )
{
  (void)flags;
  return ferrite_sqlite_file_sync( ( (File*)f )->id ) ? SQLITE_OK : SQLITE_IOERR_FSYNC;
}

static int
file_size( sqlite3_file* f, sqlite3_int64* out )
{
  sqlite3_int64 n = ferrite_sqlite_file_size( ( (File*)f )->id );

  if ( n < 0 )
    return SQLITE_IOERR_FSTAT;
  *out = n;
  return SQLITE_OK;
}

static int
file_lock( sqlite3_file* f, int level )
{
  return ferrite_sqlite_file_lock( ( (File*)f )->id, level );
}

static int
file_unlock( sqlite3_file* f, int level )
{
  ferrite_sqlite_file_unlock( ( (File*)f )->id, level );
  return SQLITE_OK;
}

static int
file_reserved( sqlite3_file* f, int* out )
{
  *out = ferrite_sqlite_file_reserved( ( (File*)f )->id );
  return SQLITE_OK;
}

static int
file_control( sqlite3_file* f, int op, void* arg )
{
  (void)f;
  (void)op;
  (void)arg;
  return SQLITE_NOTFOUND;
}

static int
file_sector_size( sqlite3_file* f )
{
  (void)f;
  /* the file system's block */
  return 4096;
}

static int
file_device( sqlite3_file* f )
{
  (void)f;
  /* a block is written whole or not at all (ext4's journal holds the data) */
  return SQLITE_IOCAP_POWERSAFE_OVERWRITE;
}

static const sqlite3_io_methods io_methods = {
  1, /* no shared memory (no WAL), no mmap */
  file_close,
  file_read,
  file_write,
  file_truncate,
  file_sync,
  file_size,
  file_lock,
  file_unlock,
  file_reserved,
  file_control,
  file_sector_size,
  file_device,
};

/* A database or its journal, one of the running call's store's files
 * (`ferrite_sqlite_file_open` says which names it takes). Temporary files
 * are in memory and never get here. */
static int
vfs_open( sqlite3_vfs* vfs, sqlite3_filename name, sqlite3_file* f, int flags, int* out )
{
  unsigned int id;

  (void)vfs;
  f->pMethods = 0;
  if ( !name )
    return SQLITE_CANTOPEN;
  id = ferrite_sqlite_file_open( name, flags );
  if ( !id )
    return SQLITE_CANTOPEN;
  ( (File*)f )->id = id;
  f->pMethods      = &io_methods;
  if ( out )
    *out = flags;
  return SQLITE_OK;
}

static int
vfs_delete( sqlite3_vfs* vfs, const char* name, int sync )
{
  (void)vfs;
  (void)sync;
  switch ( ferrite_sqlite_file_delete( name ) )
  {
    case 1:
      return SQLITE_OK;
    case 0:
      return SQLITE_IOERR_DELETE_NOENT;
    default:
      return SQLITE_IOERR_DELETE;
  }
}

static int
vfs_access( sqlite3_vfs* vfs, const char* name, int flags, int* out )
{
  (void)vfs;
  (void)flags;
  /* (as unix's: a file there with something in it) */
  *out = ferrite_sqlite_file_exists( name );
  return SQLITE_OK;
}

static int
vfs_full_pathname( sqlite3_vfs* vfs, const char* name, int n, char* out )
{
  (void)vfs;
  /* a name is the store's, as it is */
  if ( (int)strlen( name ) >= n )
    return SQLITE_CANTOPEN;
  sqlite3_snprintf( n, out, "%s", name );
  return SQLITE_OK;
}

static int
vfs_randomness( sqlite3_vfs* vfs, int n, char* out )
{
  (void)vfs;
  ferrite_sqlite_random( out, n );
  return n;
}

static int
vfs_sleep( sqlite3_vfs* vfs, int us )
{
  (void)vfs;
  return us;
}

/* the Julian day of the Unix epoch, in milliseconds */
#define UNIX_EPOCH_JD_MS 210866760000000LL

static int
vfs_current_time_int64( sqlite3_vfs* vfs, sqlite3_int64* out )
{
  (void)vfs;
  *out = UNIX_EPOCH_JD_MS + ferrite_sqlite_now_ms();
  return SQLITE_OK;
}

static int
vfs_current_time( sqlite3_vfs* vfs, double* out )
{
  sqlite3_int64 ms;

  vfs_current_time_int64( vfs, &ms );
  *out = (double)ms / 86400000.0;
  return SQLITE_OK;
}

static int
vfs_last_error( sqlite3_vfs* vfs, int n, char* out )
{
  (void)vfs;
  (void)n;
  (void)out;
  return 0;
}

static sqlite3_vfs vfs = {
  2,                    /* iVersion: xCurrentTimeInt64 */
  sizeof( File ),
  512,                  /* mxPathname */
  0,
  "ferrite",
  0,
  vfs_open,
  vfs_delete,
  vfs_access,
  vfs_full_pathname,
  0, 0, 0, 0,           /* no libraries */
  vfs_randomness,
  vfs_sleep,
  vfs_current_time,
  vfs_last_error,
  vfs_current_time_int64,
  0, 0, 0
};

int
sqlite3_os_init( void )
{
  return sqlite3_vfs_register( &vfs, 1 );
}

int
sqlite3_os_end( void )
{
  return SQLITE_OK;
}

/* the local time -------------------------------------------------------- */

/* `t` (Unix seconds) plus the zone, as a civil date (Howard Hinnant's
 * days_from_civil, inverted) */
struct tm*
ferrite_localtime_r( const time_t* t, struct tm* out )
{
  long long s    = (long long)*t + ferrite_sqlite_zone_s();
  long long days = s >= 0 ? s / 86400 : -( ( -s + 86399 ) / 86400 );
  long long secs = s - days * 86400;
  long long z    = days + 719468;
  long long era  = ( z >= 0 ? z : z - 146096 ) / 146097;
  long long doe  = z - era * 146097;
  long long yoe  = ( doe - doe / 1460 + doe / 36524 - doe / 146096 ) / 365;
  long long y    = yoe + era * 400;
  long long doy  = doe - ( 365 * yoe + yoe / 4 - yoe / 100 );
  long long mp   = ( 5 * doy + 2 ) / 153;
  long long d    = doy - ( 153 * mp + 2 ) / 5 + 1;
  long long m    = mp < 10 ? mp + 3 : mp - 9;
  int       leap;
  static const short before[12] = { 0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334 };

  if ( m <= 2 )
    y++;
  leap = ( y % 4 == 0 && y % 100 != 0 ) || y % 400 == 0;
  memset( out, 0, sizeof( *out ) );
  out->tm_year = (int)( y - 1900 );
  out->tm_mon  = (int)( m - 1 );
  out->tm_mday = (int)d;
  out->tm_hour = (int)( secs / 3600 );
  out->tm_min  = (int)( secs / 60 % 60 );
  out->tm_sec  = (int)( secs % 60 );
  /* 1970-01-01 was a Thursday */
  out->tm_wday = (int)( ( ( days % 7 ) + 11 ) % 7 );
  out->tm_yday = before[m - 1] + (int)d - 1 + ( m > 2 && leap );
  out->tm_isdst = 0;
  return out;
}

/* for Rust -------------------------------------------------------------- */

/* memory and the VFS, then sqlite3_initialize: SQLITE_OK or an error */
int
ferrite_sqlite_init( void )
{
  int rc = sqlite3_config( SQLITE_CONFIG_MALLOC, &mem_methods );

  if ( rc != SQLITE_OK )
    return rc;
  /* a small lookaside: 8 KiB a connection */
  sqlite3_config( SQLITE_CONFIG_LOOKASIDE, 256, 32 );
  return sqlite3_initialize();
}

int
ferrite_sqlite_bind_text( sqlite3_stmt* s, int i, const char* text, int n )
{
  return sqlite3_bind_text( s, i, text, n, SQLITE_TRANSIENT );
}

int
ferrite_sqlite_bind_blob( sqlite3_stmt* s, int i, const void* data, int n )
{
  return sqlite3_bind_blob( s, i, n ? data : "", n, SQLITE_TRANSIENT );
}
