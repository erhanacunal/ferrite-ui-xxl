/* ferrite-text: FreeType's system interface (replaces src/base/ftsystem.c).
 *
 * Memory comes from Rust's allocator (`ferrite_ft_alloc` & co. in
 * src/ffi.rs); there are no files: fonts are opened from memory only
 * (FT_New_Memory_Face), so FT_Stream_Open fails. */

#include <ft2build.h>
#include FT_CONFIG_CONFIG_H
#include <freetype/internal/ftdebug.h>
#include <freetype/internal/ftstream.h>
#include <freetype/ftsystem.h>
#include <freetype/fterrors.h>
#include <freetype/fttypes.h>

void* ferrite_ft_alloc( long size );
void  ferrite_ft_free( void* block );
void* ferrite_ft_realloc( void* block, long cur_size, long new_size );

static void*
ft_alloc( FT_Memory memory, long size )
{
  FT_UNUSED( memory );
  return ferrite_ft_alloc( size );
}

static void*
ft_realloc( FT_Memory memory, long cur_size, long new_size, void* block )
{
  FT_UNUSED( memory );
  return ferrite_ft_realloc( block, cur_size, new_size );
}

static void
ft_free( FT_Memory memory, void* block )
{
  FT_UNUSED( memory );
  ferrite_ft_free( block );
}

FT_BASE_DEF( FT_Error )
FT_Stream_Open( FT_Stream stream, const char* filepathname )
{
  FT_UNUSED( stream );
  FT_UNUSED( filepathname );
  return FT_THROW( Cannot_Open_Resource );
}

FT_BASE_DEF( FT_Memory )
FT_New_Memory( void )
{
  FT_Memory memory = (FT_Memory)ferrite_ft_alloc( sizeof ( *memory ) );

  if ( memory )
  {
    memory->user    = NULL;
    memory->alloc   = ft_alloc;
    memory->realloc = ft_realloc;
    memory->free    = ft_free;
  }
  return memory;
}

FT_BASE_DEF( void )
FT_Done_Memory( FT_Memory memory )
{
  ferrite_ft_free( memory );
}
