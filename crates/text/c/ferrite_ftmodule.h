/* ferrite-text: the FreeType modules built (build.rs): TrueType fonts,
 * their sfnt tables, the auto-hinter and the anti-aliased rasterizer. */
FT_USE_MODULE( FT_Module_Class, autofit_module_class )
FT_USE_MODULE( FT_Driver_ClassRec, tt_driver_class )
FT_USE_MODULE( FT_Module_Class, sfnt_module_class )
FT_USE_MODULE( FT_Renderer_Class, ft_smooth_renderer_class )
