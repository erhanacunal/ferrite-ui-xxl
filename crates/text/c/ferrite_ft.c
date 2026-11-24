/* ferrite-text: the little of FreeType src/ffi.rs calls, with plain types,
 * so Rust needs no FreeType struct layouts. Sizes in pixels, advances in
 * 1/64 pixel (26.6). Not thread-safe: the Rust side holds a lock. */

#include <ft2build.h>
#include FT_FREETYPE_H

/* a rendered glyph: 8-bit coverage, `rows` lines of `pitch` bytes */
struct ferrite_glyph {
  int width, rows, pitch;
  int left, top;          /* bitmap's left edge from the pen, top above the baseline */
  int advance;            /* 26.6 */
  const unsigned char* buffer;
};

static FT_Library library;

int
ferrite_ft_init( void )
{
  if ( library )
    return 0;
  return FT_Init_FreeType( &library );
}

int
ferrite_ft_face( const unsigned char* data, long size, void** face )
{
  return FT_New_Memory_Face( library, data, size, 0, (FT_Face*)face );
}

int
ferrite_ft_size( void* face, int px )
{
  return FT_Set_Pixel_Sizes( (FT_Face)face, 0, (FT_UInt)px );
}

/* the size set's ascender (up), descender (down, positive) and line
 * height, 26.6 */
void
ferrite_ft_metrics( void* face, int* ascender, int* descender, int* height )
{
  FT_Size_Metrics* m = &( (FT_Face)face )->size->metrics;

  *ascender  = (int)m->ascender;
  *descender = (int)-m->descender;
  *height    = (int)m->height;
}

/* glyph index of code point `cp` (0: none) */
unsigned
ferrite_ft_index( void* face, unsigned cp )
{
  return FT_Get_Char_Index( (FT_Face)face, cp );
}

/* glyph `index` at the size set: rendered (8-bit anti-aliased) if `render`,
 * else only its advance */
int
ferrite_ft_glyph( void* face, unsigned index, int render, struct ferrite_glyph* out )
{
  FT_Face      f = (FT_Face)face;
  FT_GlyphSlot g;
  FT_Error     e = FT_Load_Glyph( f, index, render ? FT_LOAD_RENDER | FT_LOAD_TARGET_LIGHT
                                                   : FT_LOAD_TARGET_LIGHT );

  if ( e )
    return e;
  g            = f->glyph;
  out->advance = (int)g->advance.x;
  out->left    = g->bitmap_left;
  out->top     = g->bitmap_top;
  if ( render && g->bitmap.pixel_mode == FT_PIXEL_MODE_GRAY )
  {
    out->width  = (int)g->bitmap.width;
    out->rows   = (int)g->bitmap.rows;
    out->pitch  = g->bitmap.pitch;
    out->buffer = g->bitmap.buffer;
  }
  else
  {
    out->width = out->rows = out->pitch = 0;
    out->buffer = 0;
  }
  return 0;
}

/* kerning between two glyphs, 26.6 */
int
ferrite_ft_kerning( void* face, unsigned left, unsigned right )
{
  FT_Vector k;

  if ( !FT_HAS_KERNING( (FT_Face)face ) ||
       FT_Get_Kerning( (FT_Face)face, left, right, FT_KERNING_DEFAULT, &k ) )
    return 0;
  return (int)k.x;
}
