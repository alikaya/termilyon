#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreText/CoreText.h>
#import <ImageIO/ImageIO.h>
#import <Metal/Metal.h>
#import <QuartzCore/QuartzCore.h>
#import <Security/Security.h>
#import <objc/runtime.h>
#include <stdint.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include <math.h>

typedef struct {
    uint32_t ch;
    uint32_t fg;
    uint32_t bg;
    uint16_t flags;
    uint16_t _pad;
} TmCell;

// Rust callbacks
extern void tm_on_app_ready(void);
extern void tm_on_draw(uint32_t win_id, void *frame_ctx, double width, double height);
extern void tm_on_resize(uint32_t win_id, double width, double height);
extern void tm_on_key_down(uint32_t win_id, uint16_t keycode, uint64_t mods, const uint8_t *utf8, size_t len);
extern void tm_on_mouse_down(uint32_t win_id, double x, double y, int32_t button, int32_t clicks, uint64_t mods);
extern void tm_on_mouse_drag(uint32_t win_id, double x, double y);
extern void tm_on_mouse_up(uint32_t win_id, double x, double y);
extern void tm_on_mouse_move(uint32_t win_id, double x, double y);
extern void tm_on_mouse_exit(uint32_t win_id);
extern void tm_on_scroll(uint32_t win_id, double x, double y, double dy, uint64_t mods);
extern void tm_on_menu_action(uint32_t win_id, uint32_t pane_id, int32_t action_id);
extern void tm_on_tab_menu_action(uint32_t win_id, uint32_t tab_idx, uint32_t pane_id, int32_t action_id);
extern void tm_on_inline_rename_commit(uint32_t win_id, uint32_t tab_idx, uint32_t pane_id,
                                       bool is_pane, const uint8_t *utf8, size_t len);
extern void tm_on_manager_action(uint32_t win_id, int32_t action,
                                 const uint8_t *a_ptr, size_t a_len,
                                 const uint8_t *b_ptr, size_t b_len,
                                 const uint8_t *c_ptr, size_t c_len,
                                 const uint8_t *d_ptr, size_t d_len);
extern void tm_on_window_close(uint32_t win_id);
extern void tm_on_app_terminate(void);
extern void tm_on_tick(void);
extern void tm_on_ipc_drain(void);

// ---------------------------------------------------------------------------
// Unified Single-Draw-Call Instanced Metal Quad + R8 CoreText Glyph Atlas
// Renders 4K/5K @ 120Hz in <0.4ms on GPU with ~2MB atlas VRAM.
// ---------------------------------------------------------------------------
typedef struct {
    float x, y, w, h;
    float u0, v0, u1, v1;
    float r, g, b, a;
    float radius;
    float stroke_w;
    float sr, sg, sb, sa;
    float fade_start, fade_end; // 80 bytes (16-byte aligned)
} TmQuad;

typedef struct {
    TmQuad *quads;
    size_t count;
    size_t cap;
    float view_w;
    float view_h;
} TmFrame;

typedef struct {
    uint64_t key; // (codepoint << 4) | style_id, 0 = empty
    float u0, v0, u1, v1;
    float w_pt, h_pt;
    float adv_pt; // exact proportional horizontal advance (for SF Pro UI text!)
} AtlasEntry;

#define ATLAS_W 2048
#define ATLAS_H 1024
#define ATLAS_HASH_CAP 4096

static id<MTLDevice> g_mtl_device = nil;
static id<MTLCommandQueue> g_mtl_queue = nil;
static id<MTLRenderPipelineState> g_mtl_pipe = nil;
static id<MTLRenderPipelineState> g_mtl_img_pipe = nil;
static id<MTLSamplerState> g_mtl_sampler = nil;
static id<MTLTexture> g_atlas_tex = nil;
static id<MTLBuffer> g_quad_buf = nil;
static size_t g_quad_buf_cap = 0;

// Hard-capped LRU Metal texture cache for Kitty Graphics Protocol (max 16 MiB)
#define IMG_CACHE_CAP 48
#define IMG_CACHE_MAX_BYTES (16 * 1024 * 1024)
#define MAX_FRAME_IMGS 64

typedef struct {
    uint64_t id;
    uint64_t last_used;
    size_t bytes;
    __strong id<MTLTexture> tex;
} ImgCacheEntry;

typedef struct {
    float x, y, w, h;
    float clip_x, clip_y, clip_w, clip_h;
    __unsafe_unretained id<MTLTexture> tex;
} FrameImgDraw;

static ImgCacheEntry g_img_cache[IMG_CACHE_CAP];
static size_t g_img_cache_bytes = 0;
static uint64_t g_img_lru_tick = 1;
static FrameImgDraw g_frame_imgs[MAX_FRAME_IMGS];
static size_t g_frame_img_count = 0;

static AtlasEntry g_atlas_map[ATLAS_HASH_CAP];
static int g_atlas_x = 1;
static int g_atlas_y = 1;
static int g_atlas_row_h = 0;
static double g_atlas_scale = 2.0;

static CTFontRef g_font_reg = NULL;
static CTFontRef g_font_bold = NULL;
static CTFontRef g_font_ui = NULL;
static CTFontRef g_font_ui_bold = NULL;
static double g_cell_w = 8.0;
static double g_cell_h = 16.0;
static double g_ascent = 12.0;
static double g_ui_cell_w = 7.0;
static double g_ui_cell_h = 14.0;
static double g_ui_ascent = 11.0;

static NSMutableDictionary<NSNumber *, NSWindow *> *g_windows = nil;
static NSWindow *g_drag_preview = nil;
static NSTimer *g_anim_timer = nil;
static TmFrame g_frame = { NULL, 0, 0, 0.0f, 0.0f };

static NSString *const kMetalShaderSource = @"\n"
"#include <metal_stdlib>\n"
"using namespace metal;\n"
"\n"
"struct TmQuad {\n"
"    float x, y, w, h;\n"
"    float u0, v0, u1, v1;\n"
"    float r, g, b, a;\n"
"    float radius;\n"
"    float stroke_w;\n"
"    float sr, sg, sb, sa;\n"
"    float fade_start, fade_end;\n"
"};\n"
"\n"
"struct Uniforms {\n"
"    float2 viewport;\n"
"};\n"
"\n"
"struct VSOut {\n"
"    float4 pos [[position]];\n"
"    float2 local_px;\n"
"    float2 size_px;\n"
"    float2 uv;\n"
"    float4 color;\n"
"    float4 stroke_color;\n"
"    float radius;\n"
"    float stroke_w;\n"
"    float fade_start;\n"
"    float fade_end;\n"
"    uint is_glyph;\n"
"};\n"
"\n"
"vertex VSOut tm_vert(uint vid [[vertex_id]],\n"
"                     uint iid [[instance_id]],\n"
"                     device const TmQuad *quads [[buffer(0)]],\n"
"                     constant Uniforms &u [[buffer(1)]]) {\n"
"    TmQuad q = quads[iid];\n"
"    float2 corner = float2(vid & 1, (vid >> 1) & 1);\n"
"    float2 px = float2(q.x, q.y) + corner * float2(q.w, q.h);\n"
"    float2 ndc = float2((px.x / u.viewport.x) * 2.0 - 1.0,\n"
"                        1.0 - (px.y / u.viewport.y) * 2.0);\n"
"    VSOut o;\n"
"    o.pos = float4(ndc, 0.0, 1.0);\n"
"    o.local_px = corner * float2(q.w, q.h);\n"
"    o.size_px = float2(q.w, q.h);\n"
"    o.uv = float2(mix(q.u0, q.u1, corner.x), mix(q.v0, q.v1, corner.y));\n"
"    o.color = float4(q.r, q.g, q.b, q.a);\n"
"    o.stroke_color = float4(q.sr, q.sg, q.sb, q.sa);\n"
"    o.radius = q.radius;\n"
"    o.stroke_w = q.stroke_w;\n"
"    o.fade_start = q.fade_start;\n"
"    o.fade_end = q.fade_end;\n"
"    o.is_glyph = (q.u1 > q.u0) ? 1u : 0u;\n"
"    return o;\n"
"}\n"
"\n"
"fragment float4 tm_frag(VSOut in [[stage_in]],\n"
"                        texture2d<float> atlas [[texture(0)]],\n"
"                        sampler samp [[sampler(0)]]) {\n"
"    if (in.is_glyph != 0u) {\n"
"        float m = atlas.sample(samp, in.uv).r;\n"
"        return float4(in.color.rgb, in.color.a * m);\n"
"    }\n"
"    if (in.radius > 0.0 || in.stroke_w > 0.0) {\n"
"        float2 half_sz = in.size_px * 0.5;\n"
"        float2 p = in.local_px - half_sz;\n"
"        float r = min(in.radius, min(half_sz.x, half_sz.y));\n"
"        float2 d = abs(p) - (half_sz - float2(r));\n"
"        float dist = length(max(d, 0.0)) + min(max(d.x, d.y), 0.0) - r;\n"
"        float aa = 0.75;\n"
"        float fill_a = 1.0 - smoothstep(-aa, aa, dist);\n"
"        float4 out_c = float4(in.color.rgb, in.color.a * fill_a);\n"
"        if (in.stroke_w > 0.0 && in.stroke_color.a > 0.0) {\n"
"            float inner = smoothstep(-in.stroke_w - aa, -in.stroke_w + aa, dist);\n"
"            float border_a = fill_a * inner * in.stroke_color.a;\n"
"            out_c.rgb = mix(out_c.rgb, in.stroke_color.rgb, border_a / max(out_c.a + border_a * (1.0 - out_c.a), 1e-5));\n"
"            out_c.a = out_c.a + border_a * (1.0 - out_c.a);\n"
"        }\n"
"        return out_c;\n"
"    }\n"
"    if (in.fade_start > 0.0 || in.fade_end > 0.0) {\n"
"        float pos = (in.size_px.y >= in.size_px.x) ? in.local_px.y : in.local_px.x;\n"
"        float span = max(in.size_px.x, in.size_px.y);\n"
"        float f0 = (in.fade_start > 0.0) ? smoothstep(0.0, min(in.fade_start, span * 0.5), pos) : 1.0;\n"
"        float f1 = (in.fade_end > 0.0) ? smoothstep(0.0, min(in.fade_end, span * 0.5), span - pos) : 1.0;\n"
"        return float4(in.color.rgb, in.color.a * min(f0, f1));\n"
"    }\n"
"    return in.color;\n"
"}\n"
"\n"
"struct ImgUniforms {\n"
"    float4 viewport;\n"
"    float4 rect;\n"
"};\n"
"struct ImgVSOut {\n"
"    float4 pos [[position]];\n"
"    float2 uv;\n"
"};\n"
"vertex ImgVSOut tm_img_vert(uint vid [[vertex_id]], constant ImgUniforms &u [[buffer(0)]]) {\n"
"    float2 corner = float2(vid & 1, (vid >> 1) & 1);\n"
"    float2 px = u.rect.xy + corner * u.rect.zw;\n"
"    float2 ndc = float2((px.x / u.viewport.x) * 2.0 - 1.0, 1.0 - (px.y / u.viewport.y) * 2.0);\n"
"    ImgVSOut o;\n"
"    o.pos = float4(ndc, 0.0, 1.0);\n"
"    o.uv = corner;\n"
"    return o;\n"
"}\n"
"fragment float4 tm_img_frag(ImgVSOut in [[stage_in]],\n"
"                            texture2d<float> img [[texture(0)]],\n"
"                            sampler samp [[sampler(0)]]) {\n"
"    return img.sample(samp, in.uv);\n"
"}\n";

static inline TmQuad *frame_push(TmFrame *f) {
    if (f->count >= f->cap) {
        size_t next = f->cap ? f->cap * 2 : 4096;
        f->quads = (TmQuad *)realloc(f->quads, next * sizeof(TmQuad));
        f->cap = next;
    }
    TmQuad *q = &f->quads[f->count++];
    memset(q, 0, sizeof(TmQuad));
    return q;
}

static void atlas_reset(void) {
    memset(g_atlas_map, 0, sizeof(g_atlas_map));
    g_atlas_x = 1;
    g_atlas_y = 1;
    g_atlas_row_h = 0;
    if (g_atlas_tex) {
        // Clear atlas texture to 0
        uint8_t *zeros = (uint8_t *)calloc(ATLAS_W * 16, 1);
        if (zeros) {
            for (int y = 0; y < ATLAS_H; y += 16) {
                [g_atlas_tex replaceRegion:MTLRegionMake2D(0, y, ATLAS_W, 16)
                               mipmapLevel:0
                                 withBytes:zeros
                               bytesPerRow:ATLAS_W];
            }
            free(zeros);
        }
    }
}

static bool init_metal_once(void) {
    if (g_mtl_pipe) return true;
    g_mtl_device = MTLCreateSystemDefaultDevice();
    if (!g_mtl_device) return false;
    g_mtl_queue = [g_mtl_device newCommandQueue];
    if (!g_mtl_queue) return false;

    NSError *err = nil;
    id<MTLLibrary> lib = [g_mtl_device newLibraryWithSource:kMetalShaderSource options:nil error:&err];
    if (!lib) {
        NSLog(@"Termilyon Metal shader compile error: %@", err);
        return false;
    }
    id<MTLFunction> vf = [lib newFunctionWithName:@"tm_vert"];
    id<MTLFunction> ff = [lib newFunctionWithName:@"tm_frag"];

    MTLRenderPipelineDescriptor *pd = [[MTLRenderPipelineDescriptor alloc] init];
    pd.vertexFunction = vf;
    pd.fragmentFunction = ff;
    pd.colorAttachments[0].pixelFormat = MTLPixelFormatBGRA8Unorm;
    pd.colorAttachments[0].blendingEnabled = YES;
    pd.colorAttachments[0].rgbBlendOperation = MTLBlendOperationAdd;
    pd.colorAttachments[0].alphaBlendOperation = MTLBlendOperationAdd;
    pd.colorAttachments[0].sourceRGBBlendFactor = MTLBlendFactorSourceAlpha;
    pd.colorAttachments[0].destinationRGBBlendFactor = MTLBlendFactorOneMinusSourceAlpha;
    pd.colorAttachments[0].sourceAlphaBlendFactor = MTLBlendFactorOne;
    pd.colorAttachments[0].destinationAlphaBlendFactor = MTLBlendFactorOneMinusSourceAlpha;

    g_mtl_pipe = [g_mtl_device newRenderPipelineStateWithDescriptor:pd error:&err];
    if (!g_mtl_pipe) {
        NSLog(@"Termilyon Metal pipeline error: %@", err);
        return false;
    }

    MTLRenderPipelineDescriptor *ipd = [[MTLRenderPipelineDescriptor alloc] init];
    ipd.vertexFunction = [lib newFunctionWithName:@"tm_img_vert"];
    ipd.fragmentFunction = [lib newFunctionWithName:@"tm_img_frag"];
    ipd.colorAttachments[0].pixelFormat = MTLPixelFormatBGRA8Unorm;
    ipd.colorAttachments[0].blendingEnabled = YES;
    ipd.colorAttachments[0].rgbBlendOperation = MTLBlendOperationAdd;
    ipd.colorAttachments[0].alphaBlendOperation = MTLBlendOperationAdd;
    ipd.colorAttachments[0].sourceRGBBlendFactor = MTLBlendFactorSourceAlpha;
    ipd.colorAttachments[0].destinationRGBBlendFactor = MTLBlendFactorOneMinusSourceAlpha;
    ipd.colorAttachments[0].sourceAlphaBlendFactor = MTLBlendFactorOne;
    ipd.colorAttachments[0].destinationAlphaBlendFactor = MTLBlendFactorOneMinusSourceAlpha;
    g_mtl_img_pipe = [g_mtl_device newRenderPipelineStateWithDescriptor:ipd error:&err];

    MTLSamplerDescriptor *sd = [[MTLSamplerDescriptor alloc] init];
    sd.minFilter = MTLSamplerMinMagFilterLinear;
    sd.magFilter = MTLSamplerMinMagFilterLinear;
    g_mtl_sampler = [g_mtl_device newSamplerStateWithDescriptor:sd];

    MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR8Unorm
                                                                                  width:ATLAS_W
                                                                                 height:ATLAS_H
                                                                              mipmapped:NO];
    td.usage = MTLTextureUsageShaderRead;
    td.storageMode = MTLStorageModeManaged;
    g_atlas_tex = [g_mtl_device newTextureWithDescriptor:td];
    atlas_reset();
    return g_atlas_tex != nil;
}

static AtlasEntry *atlas_lookup_or_rasterize(uint32_t codepoint, uint32_t style) {
    if (!g_atlas_tex) return NULL;
    uint64_t key = ((uint64_t)codepoint << 4) | (style & 0xF);
    uint32_t mask = ATLAS_HASH_CAP - 1;
    uint32_t idx = (uint32_t)((key * 11400714819323198485ULL) >> 52) & mask;
    for (uint32_t probe = 0; probe < ATLAS_HASH_CAP; probe++) {
        AtlasEntry *e = &g_atlas_map[(idx + probe) & mask];
        if (e->key == key) return e;
        if (e->key == 0) {
            // Rasterize glyph into grayscale bitmap at native Retina scale
            CTFontRef base_font = g_font_reg;
            double cw = g_cell_w, ch = g_cell_h, asc = g_ascent;
            if (style == 1) base_font = g_font_bold;
            else if (style == 2) { base_font = g_font_ui; cw = g_ui_cell_w; ch = g_ui_cell_h; asc = g_ui_ascent; }
            else if (style == 3) { base_font = g_font_ui_bold; cw = g_ui_cell_w; ch = g_ui_cell_h; asc = g_ui_ascent; }
            if (!base_font) return NULL;

            double scale = g_atlas_scale;
            int gw = (int)ceil(cw * scale) + 2;
            int gh = (int)ceil(ch * scale) + 2;
            if (gw < 4) gw = 4;
            if (gh < 4) gh = 4;

            if (g_atlas_x + gw + 1 >= ATLAS_W) {
                g_atlas_x = 1;
                g_atlas_y += g_atlas_row_h + 1;
                g_atlas_row_h = 0;
            }
            if (g_atlas_y + gh + 1 >= ATLAS_H) {
                // Atlas full -> reset and retry
                atlas_reset();
                return atlas_lookup_or_rasterize(codepoint, style);
            }

            uint8_t *buf = (uint8_t *)calloc((size_t)(gw * gh), 1);
            if (!buf) return NULL;
            CGColorSpaceRef cs = CGColorSpaceCreateDeviceGray();
            CGContextRef bctx = CGBitmapContextCreate(buf, (size_t)gw, (size_t)gh, 8, (size_t)gw, cs, (CGBitmapInfo)kCGImageAlphaNone);
            CGColorSpaceRelease(cs);

            double adv_pt = cw;
            if (bctx) {
                CGContextSetAllowsAntialiasing(bctx, true);
                CGContextSetShouldAntialias(bctx, true);
                CGContextSetAllowsFontSmoothing(bctx, true);
                CGContextSetShouldSmoothFonts(bctx, true);
                CGContextScaleCTM(bctx, scale, scale);
                CGContextSetGrayFillColor(bctx, 1.0, 1.0);

                UniChar ubuf[2];
                CFIndex ulen = 0;
                if (codepoint <= 0xFFFF) {
                    ubuf[0] = (UniChar)codepoint;
                    ulen = 1;
                } else {
                    uint32_t v = codepoint - 0x10000;
                    ubuf[0] = (UniChar)(0xD800 + (v >> 10));
                    ubuf[1] = (UniChar)(0xDC00 + (v & 0x3FF));
                    ulen = 2;
                }

                CTFontRef draw_font = base_font;
                CTFontRef fb_font = NULL;
                CGGlyph glyph = 0;
                if (ulen == 1) {
                    CTFontGetGlyphsForCharacters(base_font, ubuf, &glyph, 1);
                }
                if (glyph == 0) {
                    CFStringRef s = CFStringCreateWithCharacters(kCFAllocatorDefault, ubuf, ulen);
                    if (s) {
                        fb_font = CTFontCreateForString(base_font, s, CFRangeMake(0, ulen));
                        if (fb_font && CTFontGetGlyphsForCharacters(fb_font, ubuf, &glyph, 1) && glyph != 0) {
                            draw_font = fb_font;
                        }
                        CFRelease(s);
                    }
                }
                if (glyph != 0) {
                    CGSize adv = CGSizeZero;
                    CTFontGetAdvancesForGlyphs(draw_font, kCTFontOrientationHorizontal, &glyph, &adv, 1);
                    if (adv.width > 0.5) adv_pt = adv.width;
                    // Baseline in bottom-up CGBitmapContext
                    CGPoint pt = CGPointMake(0.5, ch - asc - 1.0);
                    CTFontDrawGlyphs(draw_font, &glyph, &pt, 1, bctx);
                }
                if (fb_font) CFRelease(fb_font);
                CGContextRelease(bctx);
            }

            // CGBitmapContext memory row 0 is already top-down, matching Metal UV sampling directly!
            [g_atlas_tex replaceRegion:MTLRegionMake2D((NSUInteger)g_atlas_x, (NSUInteger)g_atlas_y, (NSUInteger)gw, (NSUInteger)gh)
                           mipmapLevel:0
                             withBytes:buf
                           bytesPerRow:(NSUInteger)gw];
            free(buf);

            e->key = key;
            e->u0 = (float)g_atlas_x / (float)ATLAS_W;
            e->v0 = (float)g_atlas_y / (float)ATLAS_H;
            e->u1 = (float)(g_atlas_x + gw) / (float)ATLAS_W;
            e->v1 = (float)(g_atlas_y + gh) / (float)ATLAS_H;
            e->w_pt = (float)gw / (float)scale;
            e->h_pt = (float)gh / (float)scale;
            e->adv_pt = (float)adv_pt;

            g_atlas_x += gw + 1;
            if (gh > g_atlas_row_h) g_atlas_row_h = gh;
            return e;
        }
    }
    return NULL;
}

void tm_set_font(const char *family_utf8, double size) {
    if (size < 6.0) size = 6.0;
    if (size > 72.0) size = 72.0;
    if (g_font_reg) { CFRelease(g_font_reg); g_font_reg = NULL; }
    if (g_font_bold) { CFRelease(g_font_bold); g_font_bold = NULL; }
    if (g_font_ui) { CFRelease(g_font_ui); g_font_ui = NULL; }
    if (g_font_ui_bold) { CFRelease(g_font_ui_bold); g_font_ui_bold = NULL; }

    NSString *fam = (family_utf8 && family_utf8[0])
        ? [NSString stringWithUTF8String:family_utf8]
        : @"Menlo";
    NSFont *nf = [NSFont fontWithName:fam size:size];
    if (!nf) nf = [NSFont monospacedSystemFontOfSize:size weight:NSFontWeightRegular];
    g_font_reg = (CTFontRef)CFBridgingRetain(nf);

    NSFont *bf = [[NSFontManager sharedFontManager] convertFont:nf toHaveTrait:NSBoldFontMask];
    if (!bf) bf = [NSFont monospacedSystemFontOfSize:size weight:NSFontWeightBold];
    g_font_bold = (CTFontRef)CFBridgingRetain(bf);

    NSFont *uif = [NSFont systemFontOfSize:12.0 weight:NSFontWeightMedium];
    NSFont *uib = [NSFont systemFontOfSize:10.5 weight:NSFontWeightSemibold];
    g_font_ui = (CTFontRef)CFBridgingRetain(uif);
    g_font_ui_bold = (CTFontRef)CFBridgingRetain(uib);

    UniChar m_ch = 'M';
    CGGlyph m_glyph = 0;
    CGSize adv = CGSizeZero;
    CTFontGetGlyphsForCharacters(g_font_reg, &m_ch, &m_glyph, 1);
    CTFontGetAdvancesForGlyphs(g_font_reg, kCTFontOrientationHorizontal, &m_glyph, &adv, 1);
    g_cell_w = ceil(adv.width > 1.0 ? adv.width : size * 0.6);
    g_ascent = ceil(CTFontGetAscent(g_font_reg));
    double descent = ceil(CTFontGetDescent(g_font_reg));
    double leading = ceil(CTFontGetLeading(g_font_reg));
    g_cell_h = g_ascent + descent + leading + 2.0;
    if (g_cell_h < 8.0) g_cell_h = ceil(size * 1.25);

    CGGlyph u_glyph = 0;
    CGSize u_adv = CGSizeZero;
    CTFontGetGlyphsForCharacters(g_font_ui, &m_ch, &u_glyph, 1);
    CTFontGetAdvancesForGlyphs(g_font_ui, kCTFontOrientationHorizontal, &u_glyph, &u_adv, 1);
    g_ui_cell_w = ceil(u_adv.width > 1.0 ? u_adv.width : 10.0);
    g_ui_ascent = ceil(CTFontGetAscent(g_font_ui));
    g_ui_cell_h = ceil(g_ui_ascent + CTFontGetDescent(g_font_ui) + 2.0);

    atlas_reset();
}

void tm_font_metrics(double *out_w, double *out_h) {
    if (!g_font_reg) tm_set_font("Menlo", 13.0);
    if (out_w) *out_w = g_cell_w;
    if (out_h) *out_h = g_cell_h;
}

@interface TmMenuActionTarget : NSObject
@property (nonatomic, assign) uint32_t winId;
@property (nonatomic, assign) uint32_t tabIdx;
@property (nonatomic, assign) uint32_t paneId;
@end

@implementation TmMenuActionTarget
- (void)handleMenuItem:(NSMenuItem *)sender {
    tm_on_menu_action(self.winId, self.paneId, (int32_t)sender.tag);
}
- (void)handleTabMenuItem:(NSMenuItem *)sender {
    tm_on_tab_menu_action(self.winId, self.tabIdx, self.paneId, (int32_t)sender.tag);
}
@end

static TmMenuActionTarget *g_menu_target = nil;

@interface TermilyonCanvasView : NSView <CALayerDelegate>
@property (nonatomic, assign) uint32_t winId;
@property (nonatomic, strong) NSTrackingArea *trackingArea;
@property (nonatomic, strong) CAMetalLayer *metalLayer;
@property (nonatomic, assign) BOOL redrawScheduled;
- (void)scheduleRedraw;
- (void)renderMetalFrame;
@end

@implementation TermilyonCanvasView

- (BOOL)isFlipped { return YES; }
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)isOpaque { return YES; }
- (BOOL)wantsUpdateLayer { return YES; }

- (instancetype)initWithFrame:(NSRect)frameRect {
    self = [super initWithFrame:frameRect];
    if (self) {
        self.layerContentsRedrawPolicy = NSViewLayerContentsRedrawDuringViewResize;
        CAMetalLayer *ml = [CAMetalLayer layer];
        if (init_metal_once()) {
            ml.device = g_mtl_device;
            ml.pixelFormat = MTLPixelFormatBGRA8Unorm;
            ml.framebufferOnly = YES;
            ml.displaySyncEnabled = YES;
            ml.opaque = YES;
        }
        ml.delegate = self;
        self.metalLayer = ml;
        self.layer = ml;
        self.wantsLayer = YES;
    }
    return self;
}

- (void)scheduleRedraw {
    if (self.redrawScheduled) return;
    self.redrawScheduled = YES;
    dispatch_async(dispatch_get_main_queue(), ^{
        self.redrawScheduled = NO;
        [self renderMetalFrame];
    });
}

- (void)viewDidChangeBackingProperties {
    [super viewDidChangeBackingProperties];
    double scale = self.window ? self.window.backingScaleFactor : 2.0;
    if (scale < 1.0) scale = 1.0;
    if (fabs(scale - g_atlas_scale) > 0.05) {
        g_atlas_scale = scale;
        atlas_reset();
    }
    [self scheduleRedraw];
}

- (void)updateLayer {
    [self renderMetalFrame];
}

- (void)displayLayer:(CALayer *)layer {
    (void)layer;
    [self renderMetalFrame];
}

- (void)renderMetalFrame {
    if (!init_metal_once()) return;
    CAMetalLayer *ml = self.metalLayer;
    if (!ml) return;

    double w = self.bounds.size.width;
    double h = self.bounds.size.height;
    if (w <= 1.0 || h <= 1.0) return;

    double scale = self.window ? self.window.backingScaleFactor : 2.0;
    if (scale < 1.0) scale = 1.0;
    if (fabs(scale - g_atlas_scale) > 0.05) {
        g_atlas_scale = scale;
        atlas_reset();
    }

    ml.contentsScale = scale;
    CGSize targetSize = CGSizeMake(round(w * scale), round(h * scale));
    if (!CGSizeEqualToSize(ml.drawableSize, targetSize)) {
        ml.drawableSize = targetSize;
    }

    g_frame.count = 0;
    g_frame_img_count = 0;
    g_frame.view_w = (float)w;
    g_frame.view_h = (float)h;
    tm_on_draw(self.winId, &g_frame, w, h);

    @autoreleasepool {
        id<CAMetalDrawable> drawable = [ml nextDrawable];
        if (!drawable) return;

        size_t bytes = g_frame.count * sizeof(TmQuad);
        if (bytes > g_quad_buf_cap) {
            size_t alloc_sz = bytes < 262144 ? 262144 : bytes * 2;
            g_quad_buf = [g_mtl_device newBufferWithLength:alloc_sz options:MTLResourceStorageModeShared];
            g_quad_buf_cap = alloc_sz;
        }
        if (g_frame.count > 0 && g_quad_buf) {
            memcpy([g_quad_buf contents], g_frame.quads, bytes);
        }

        MTLRenderPassDescriptor *rpd = [MTLRenderPassDescriptor renderPassDescriptor];
        rpd.colorAttachments[0].texture = drawable.texture;
        rpd.colorAttachments[0].loadAction = MTLLoadActionClear;
        rpd.colorAttachments[0].storeAction = MTLStoreActionStore;
        rpd.colorAttachments[0].clearColor = MTLClearColorMake(16.0/255.0, 18.0/255.0, 21.0/255.0, 1.0);

        id<MTLCommandBuffer> cb = [g_mtl_queue commandBuffer];
        id<MTLRenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:rpd];
        if (g_frame.count > 0 && g_quad_buf) {
            float uniforms[2] = { (float)w, (float)h };
            [enc setRenderPipelineState:g_mtl_pipe];
            [enc setVertexBuffer:g_quad_buf offset:0 atIndex:0];
            [enc setVertexBytes:uniforms length:sizeof(uniforms) atIndex:1];
            [enc setFragmentTexture:g_atlas_tex atIndex:0];
            [enc setFragmentSamplerState:g_mtl_sampler atIndex:0];
            [enc drawPrimitives:MTLPrimitiveTypeTriangleStrip
                    vertexStart:0
                    vertexCount:4
                  instanceCount:g_frame.count];
        }
        if (g_frame_img_count > 0 && g_mtl_img_pipe) {
            [enc setRenderPipelineState:g_mtl_img_pipe];
            [enc setFragmentSamplerState:g_mtl_sampler atIndex:0];
            NSUInteger dw = drawable.texture.width;
            NSUInteger dh = drawable.texture.height;
            for (size_t i = 0; i < g_frame_img_count; i++) {
                FrameImgDraw *d = &g_frame_imgs[i];
                if (!d->tex) continue;
                int sx = (int)floor(d->clip_x * scale);
                int sy = (int)floor(d->clip_y * scale);
                int sw = (int)ceil(d->clip_w * scale);
                int sh = (int)ceil(d->clip_h * scale);
                if (sx < 0) { sw += sx; sx = 0; }
                if (sy < 0) { sh += sy; sy = 0; }
                if (sx >= (int)dw || sy >= (int)dh || sw <= 0 || sh <= 0) continue;
                if (sx + sw > (int)dw) sw = (int)dw - sx;
                if (sy + sh > (int)dh) sh = (int)dh - sy;
                MTLScissorRect sc = { (NSUInteger)sx, (NSUInteger)sy, (NSUInteger)sw, (NSUInteger)sh };
                [enc setScissorRect:sc];
                struct { float vx, vy, p0, p1, rx, ry, rw, rh; } iu = {
                    (float)w, (float)h, 0.0f, 0.0f, d->x, d->y, d->w, d->h
                };
                [enc setVertexBytes:&iu length:sizeof(iu) atIndex:0];
                [enc setFragmentTexture:d->tex atIndex:0];
                [enc drawPrimitives:MTLPrimitiveTypeTriangleStrip vertexStart:0 vertexCount:4];
            }
        }
        [enc endEncoding];
        [cb presentDrawable:drawable];
        [cb commit];
    }
}

- (void)updateTrackingAreas {
    [super updateTrackingAreas];
    if (self.trackingArea) {
        [self removeTrackingArea:self.trackingArea];
    }
    NSTrackingAreaOptions opts = NSTrackingMouseMoved | NSTrackingMouseEnteredAndExited |
                                 NSTrackingActiveAlways | NSTrackingInVisibleRect;
    self.trackingArea = [[NSTrackingArea alloc] initWithRect:self.bounds
                                                     options:opts
                                                       owner:self
                                                    userInfo:nil];
    [self addTrackingArea:self.trackingArea];
}

- (void)setFrameSize:(NSSize)newSize {
    [super setFrameSize:newSize];
    if (self.metalLayer) {
        self.metalLayer.frame = self.bounds;
    }
    tm_on_resize(self.winId, newSize.width, newSize.height);
    [self renderMetalFrame];
}

- (void)keyDown:(NSEvent *)event {
    NSString *chars = [event characters];
    const char *utf8 = chars ? [chars UTF8String] : "";
    size_t len = utf8 ? strlen(utf8) : 0;
    tm_on_key_down(self.winId, [event keyCode], (uint64_t)[event modifierFlags], (const uint8_t *)utf8, len);
}

- (BOOL)performKeyEquivalent:(NSEvent *)event {
    NSEventModifierFlags mods = [event modifierFlags] & NSEventModifierFlagDeviceIndependentFlagsMask;
    if ((mods & NSEventModifierFlagCommand) != 0) {
        NSString *c = [[event charactersIgnoringModifiers] lowercaseString];
        if ([c isEqualToString:@"q"] || [c isEqualToString:@"h"] || [c isEqualToString:@"m"]) {
            return [super performKeyEquivalent:event];
        }
        const char *utf8 = c ? [c UTF8String] : "";
        tm_on_key_down(self.winId, [event keyCode], (uint64_t)[event modifierFlags],
                       (const uint8_t *)utf8, utf8 ? strlen(utf8) : 0);
        return YES;
    }
    return [super performKeyEquivalent:event];
}

- (double)titlebarInset {
    if (!self.window) return 0.0;
    double vh = self.bounds.size.height;
    double ch = [self.window contentLayoutRect].size.height;
    double inset = vh - ch;
    return inset > 1.0 ? inset : 0.0;
}

- (void)mouseDown:(NSEvent *)event {
    NSPoint p = [self convertPoint:[event locationInWindow] fromView:nil];
    if (p.y < [self titlebarInset]) {
        [self.window performWindowDragWithEvent:event];
        return;
    }
    tm_on_mouse_down(self.winId, p.x, p.y, 1, (int32_t)[event clickCount], (uint64_t)[event modifierFlags]);
}

- (void)rightMouseDown:(NSEvent *)event {
    NSPoint p = [self convertPoint:[event locationInWindow] fromView:nil];
    tm_on_mouse_down(self.winId, p.x, p.y, 3, (int32_t)[event clickCount], (uint64_t)[event modifierFlags]);
}

- (void)otherMouseDown:(NSEvent *)event {
    if ([event buttonNumber] == 2) {
        NSPoint p = [self convertPoint:[event locationInWindow] fromView:nil];
        tm_on_mouse_down(self.winId, p.x, p.y, 2, (int32_t)[event clickCount], (uint64_t)[event modifierFlags]);
    }
}

- (void)mouseDragged:(NSEvent *)event {
    NSPoint p = [self convertPoint:[event locationInWindow] fromView:nil];
    tm_on_mouse_drag(self.winId, p.x, p.y);
}

- (void)mouseUp:(NSEvent *)event {
    NSPoint p = [self convertPoint:[event locationInWindow] fromView:nil];
    tm_on_mouse_up(self.winId, p.x, p.y);
}

- (void)mouseMoved:(NSEvent *)event {
    NSPoint p = [self convertPoint:[event locationInWindow] fromView:nil];
    tm_on_mouse_move(self.winId, p.x, p.y);
}

- (void)mouseExited:(NSEvent *)event {
    (void)event;
    tm_on_mouse_exit(self.winId);
}

- (void)scrollWheel:(NSEvent *)event {
    NSPoint p = [self convertPoint:[event locationInWindow] fromView:nil];
    double dy = [event scrollingDeltaY];
    if (![event hasPreciseScrollingDeltas]) dy *= 12.0;
    tm_on_scroll(self.winId, p.x, p.y, dy, (uint64_t)[event modifierFlags]);
}

@end

@interface TmTitlebarBadgeView : NSView
@property (nonatomic, strong) CALayer *iconLayer;
@property (nonatomic, strong) NSTextField *titleLabel;
@property (nonatomic, assign) CGFloat centerY;
@end

@implementation TmTitlebarBadgeView
- (BOOL)isFlipped { return YES; }

- (NSView *)hitTest:(NSPoint)point {
    (void)point;
    return nil; // Pass all mouse events through for native window dragging
}

- (void)layoutBadge {
    CGFloat midY = self.centerY > 0.0 ? self.centerY : (self.bounds.size.height * 0.5);
    CGFloat iconSz = 16.0;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    self.iconLayer.frame = CGRectMake(0.0, round(midY - iconSz * 0.5), iconSz, iconSz);
    [CATransaction commit];
    [self.titleLabel sizeToFit];
    NSSize ts = self.titleLabel.frame.size;
    CGFloat maxW = fmax(40.0, self.bounds.size.width - (iconSz + 7.0) - 12.0);
    CGFloat w = fmin(ts.width, maxW);
    CGFloat h = ts.height;
    self.titleLabel.frame = NSMakeRect(iconSz + 7.0, round(midY - h * 0.5) - 0.5, w, h);
}

- (void)resizeWithOldSuperviewSize:(NSSize)oldSize {
    [super resizeWithOldSuperviewSize:oldSize];
    [self layoutBadge];
}
@end

static CGImageRef tm_rasterize_icon_32(NSImage *src) {
    if (!src) return NULL;
    size_t px = 32;
    CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
    CGContextRef ctx = CGBitmapContextCreate(NULL, px, px, 8, px * 4, cs,
        kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big);
    CGColorSpaceRelease(cs);
    if (!ctx) return NULL;
    NSGraphicsContext *ngc = [NSGraphicsContext graphicsContextWithCGContext:ctx flipped:NO];
    [NSGraphicsContext saveGraphicsState];
    [NSGraphicsContext setCurrentContext:ngc];
    [src drawInRect:NSMakeRect(0, 0, px, px) fromRect:NSZeroRect operation:NSCompositingOperationSourceOver fraction:1.0];
    [NSGraphicsContext restoreGraphicsState];
    CGImageRef out = CGBitmapContextCreateImage(ctx);
    CGContextRelease(ctx);
    return out;
}

@interface TmWindowDelegate : NSObject <NSWindowDelegate>
@property (nonatomic, assign) uint32_t winId;
@property (nonatomic, strong) TmTitlebarBadgeView *badgeView;
@end

@implementation TmWindowDelegate
- (void)windowDidBecomeKey:(NSNotification *)notification {
    (void)notification;
    if (self.badgeView) self.badgeView.alphaValue = 1.0;
}

- (void)windowDidResignKey:(NSNotification *)notification {
    (void)notification;
    if (self.badgeView) self.badgeView.alphaValue = 0.52;
}

- (void)windowWillClose:(NSNotification *)notification {
    (void)notification;
    uint32_t wid = self.winId;
    [g_windows removeObjectForKey:@(wid)];
    tm_on_window_close(wid);
}
@end

@interface TmAppDelegate : NSObject <NSApplicationDelegate>
@end

@implementation TmAppDelegate
- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;
    [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
    [NSApp setAppearance:[NSAppearance appearanceNamed:NSAppearanceNameDarkAqua]];

    NSMenu *mainMenu = [[NSMenu alloc] init];
    NSMenuItem *appItem = [[NSMenuItem alloc] init];
    [mainMenu addItem:appItem];
    NSMenu *appMenu = [[NSMenu alloc] initWithTitle:@"Termilyon"];
    [appMenu addItemWithTitle:@"Quit Termilyon" action:@selector(terminate:) keyEquivalent:@"q"];
    [appItem setSubmenu:appMenu];

    NSMenuItem *editItem = [[NSMenuItem alloc] init];
    [mainMenu addItem:editItem];
    NSMenu *editMenu = [[NSMenu alloc] initWithTitle:@"Edit"];
    [editMenu addItemWithTitle:@"Cut" action:@selector(cut:) keyEquivalent:@"x"];
    [editMenu addItemWithTitle:@"Copy" action:@selector(copy:) keyEquivalent:@"c"];
    [editMenu addItemWithTitle:@"Paste" action:@selector(paste:) keyEquivalent:@"v"];
    [editMenu addItemWithTitle:@"Select All" action:@selector(selectAll:) keyEquivalent:@"a"];
    [editItem setSubmenu:editMenu];
    [NSApp setMainMenu:mainMenu];

    tm_on_app_ready();
    [NSApp activateIgnoringOtherApps:YES];
}

- (BOOL)applicationShouldTerminateAfterLastWindowClosed:(NSApplication *)sender {
    (void)sender;
    return YES;
}

- (void)applicationWillTerminate:(NSNotification *)notification {
    (void)notification;
    tm_on_app_terminate();
}
@end

static TmAppDelegate *g_app_delegate = nil;

void tm_run_app(void) {
    @autoreleasepool {
        g_windows = [NSMutableDictionary dictionary];
        g_menu_target = [[TmMenuActionTarget alloc] init];
        init_metal_once();
        if (!g_font_reg) tm_set_font("Menlo", 13.0);
        NSApplication *app = [NSApplication sharedApplication];
        g_app_delegate = [[TmAppDelegate alloc] init];
        [app setDelegate:g_app_delegate];
        [app run];
    }
}

void tm_create_window(uint32_t win_id, double w, double h, bool center_at_cursor) {
    @autoreleasepool {
        NSRect screenFrame = [[NSScreen mainScreen] visibleFrame];
        NSPoint mouse = [NSEvent mouseLocation];
        double init_w = center_at_cursor ? 220.0 : w;
        double init_h = center_at_cursor ? 148.0 : h;
        double ox = center_at_cursor
            ? round(mouse.x - init_w * 0.5)
            : round(screenFrame.origin.x + (screenFrame.size.width - w) * 0.5);
        double oy = center_at_cursor
            ? round(mouse.y - init_h * 0.5)
            : round(screenFrame.origin.y + (screenFrame.size.height - h) * 0.5);

        NSWindowStyleMask mask = NSWindowStyleMaskTitled | NSWindowStyleMaskClosable |
                                 NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskResizable |
                                 NSWindowStyleMaskFullSizeContentView;
        NSWindow *win = [[NSWindow alloc] initWithContentRect:NSMakeRect(ox, oy, init_w, init_h)
                                                    styleMask:mask
                                                      backing:NSBackingStoreBuffered
                                                        defer:NO];
        [win setTitle:@"Termilyon"];
        [win setAppearance:[NSAppearance appearanceNamed:NSAppearanceNameDarkAqua]];
        [win setTitlebarAppearsTransparent:YES];
        [win setTitleVisibility:NSWindowTitleHidden];
        [win setBackgroundColor:[NSColor colorWithSRGBRed:16.0/255.0 green:18.0/255.0 blue:21.0/255.0 alpha:1.0]];

        TermilyonCanvasView *view = [[TermilyonCanvasView alloc] initWithFrame:NSMakeRect(0, 0, init_w, init_h)];
        view.winId = win_id;
        [win setContentView:view];
        [win makeFirstResponder:view];

        TmTitlebarBadgeView *badge = nil;
        NSButton *zoomBtn = [win standardWindowButton:NSWindowZoomButton];
        if (zoomBtn && zoomBtn.superview) {
            NSRect zfInView = [view convertRect:zoomBtn.frame fromView:zoomBtn.superview];
            CGFloat bx = ceil(NSMaxX(zfInView)) + 12.0;
            CGFloat tbH = [view titlebarInset];
            if (tbH < 24.0) tbH = 28.0;
            CGFloat bw = fmax(120.0, init_w - bx - 12.0);
            badge = [[TmTitlebarBadgeView alloc] initWithFrame:NSMakeRect(bx, 0.0, bw, tbH)];
            badge.wantsLayer = YES;
            badge.autoresizingMask = NSViewWidthSizable | NSViewMaxYMargin;
            badge.centerY = NSMidY(zfInView);

            CALayer *il = [CALayer layer];
            il.contentsGravity = kCAGravityResizeAspect;
            il.contentsScale = 2.0;
            CGImageRef appCg = tm_rasterize_icon_32([NSApp applicationIconImage]);
            if (appCg) {
                il.contents = (__bridge id)appCg;
                CGImageRelease(appCg);
            }
            badge.iconLayer = il;
            [badge.layer addSublayer:il];

            NSTextField *lbl = [NSTextField labelWithString:@"Termilyon"];
            lbl.font = [NSFont systemFontOfSize:13.0 weight:NSFontWeightSemibold];
            lbl.textColor = [NSColor colorWithSRGBRed:0.89 green:0.91 blue:0.94 alpha:1.0];
            lbl.lineBreakMode = NSLineBreakByTruncatingTail;
            badge.titleLabel = lbl;
            [badge addSubview:lbl];

            [badge layoutBadge];
            [view addSubview:badge];
        }

        TmWindowDelegate *del = [[TmWindowDelegate alloc] init];
        del.winId = win_id;
        del.badgeView = badge;
        [win setDelegate:del];
        objc_setAssociatedObject(win, "tm_delegate", del, OBJC_ASSOCIATION_RETAIN_NONATOMIC);

        g_windows[@(win_id)] = win;
        [win makeKeyAndOrderFront:nil];
        [view scheduleRedraw];

        if (center_at_cursor) {
            [win setAlphaValue:0.88];
            NSDate *start = [NSDate date];
            double duration = 0.23;
            __block NSTimer *t = [NSTimer scheduledTimerWithTimeInterval:0.008 repeats:YES block:^(NSTimer *timer) {
                double elapsed = -[start timeIntervalSinceNow];
                double u = elapsed / duration;
                if (u >= 1.0) u = 1.0;
                double e = 1.0 - pow(1.0 - u, 3.0);
                double cw = round(220.0 + (w - 220.0) * e);
                double ch = round(148.0 + (h - 148.0) * e);
                NSRect r = NSMakeRect(round(mouse.x - cw * 0.5), round(mouse.y - ch * 0.5), cw, ch);
                [win setFrame:r display:YES];
                [win setAlphaValue:0.88 + 0.12 * e];
                if (u >= 1.0) {
                    [timer invalidate];
                    t = nil;
                }
            }];
            (void)t;
        }
    }
}

void tm_close_window(uint32_t win_id) {
    NSWindow *win = g_windows[@(win_id)];
    if (win) [win close];
}

void tm_set_window_title_and_icon(uint32_t win_id,
                                  const uint8_t *title_ptr, size_t title_len,
                                  const uint8_t *icon_ptr, size_t icon_len,
                                  uint32_t tint_rgb) {
    @autoreleasepool {
        NSWindow *win = g_windows[@(win_id)];
        if (!win) return;
        NSString *title = (title_ptr && title_len > 0)
            ? [[NSString alloc] initWithBytes:title_ptr length:title_len encoding:NSUTF8StringEncoding]
            : @"Termilyon";
        if (title && ![[win title] isEqualToString:title]) {
            [win setTitle:title];
        }
        TmWindowDelegate *del = (TmWindowDelegate *)objc_getAssociatedObject(win, "tm_delegate");
        TmTitlebarBadgeView *badge = del.badgeView;
        if (!badge) return;

        NSString *iconSpec = (icon_ptr && icon_len > 0)
            ? [[NSString alloc] initWithBytes:icon_ptr length:icon_len encoding:NSUTF8StringEncoding]
            : @"";

        NSImage *img = nil;
        if ([iconSpec hasPrefix:@"/"]) {
            if ([[NSFileManager defaultManager] fileExistsAtPath:iconSpec]) {
                img = [[NSWorkspace sharedWorkspace] iconForFile:iconSpec];
                if (img) {
                    img = [img copy];
                    [img setSize:NSMakeSize(16.0, 16.0)];
                    [img setTemplate:NO];
                }
            }
        } else if (iconSpec.length > 0) {
            NSImage *sym = [NSImage imageWithSystemSymbolName:iconSpec accessibilityDescription:nil];
            if (sym) {
                NSImageSymbolConfiguration *cfg =
                    [NSImageSymbolConfiguration configurationWithPointSize:13.0 weight:NSFontWeightMedium];
                if (tint_rgb != 0) {
                    CGFloat r = ((tint_rgb >> 16) & 0xFF) / 255.0;
                    CGFloat g = ((tint_rgb >> 8) & 0xFF) / 255.0;
                    CGFloat b = (tint_rgb & 0xFF) / 255.0;
                    NSColor *c = [NSColor colorWithSRGBRed:r green:g blue:b alpha:1.0];
                    cfg = [cfg configurationByApplyingConfiguration:
                           [NSImageSymbolConfiguration configurationWithHierarchicalColor:c]];
                }
                img = [sym imageWithSymbolConfiguration:cfg];
            }
        }
        if (!img) {
            img = [NSApp applicationIconImage];
        }
        CGImageRef cgImg = tm_rasterize_icon_32(img);
        if (cgImg) {
            [CATransaction begin];
            [CATransaction setDisableActions:YES];
            badge.iconLayer.contents = (__bridge id)cgImg;
            [CATransaction commit];
            CGImageRelease(cgImg);
        }
        badge.titleLabel.stringValue = title ?: @"Termilyon";
        [badge layoutBadge];
    }
}

void tm_present_window(uint32_t win_id) {
    NSWindow *win = g_windows[@(win_id)];
    if (win) {
        [win makeKeyAndOrderFront:nil];
        [NSApp activateIgnoringOtherApps:YES];
    }
}

void tm_set_cursor(int32_t kind) {
    switch (kind) {
        case 1: [[NSCursor resizeLeftRightCursor] set]; break;
        case 2: [[NSCursor resizeUpDownCursor] set]; break;
        case 3: [[NSCursor openHandCursor] set]; break;
        default: [[NSCursor arrowCursor] set]; break;
    }
}

double tm_window_titlebar_inset(uint32_t win_id) {
    NSWindow *win = g_windows[@(win_id)];
    if (!win) return 0.0;
    NSView *cv = [win contentView];
    if (!cv) return 0.0;
    double inset = cv.bounds.size.height - [win contentLayoutRect].size.height;
    return inset > 1.0 ? inset : 0.0;
}

void tm_invalidate_window(uint32_t win_id) {
    if ([NSThread isMainThread]) {
        NSWindow *win = g_windows[@(win_id)];
        TermilyonCanvasView *v = (TermilyonCanvasView *)[win contentView];
        if ([v isKindOfClass:[TermilyonCanvasView class]]) [v scheduleRedraw];
    } else {
        dispatch_async(dispatch_get_main_queue(), ^{
            NSWindow *win = g_windows[@(win_id)];
            TermilyonCanvasView *v = (TermilyonCanvasView *)[win contentView];
            if ([v isKindOfClass:[TermilyonCanvasView class]]) [v scheduleRedraw];
        });
    }
}

void tm_dispatch_ipc(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        tm_on_ipc_drain();
    });
}

void tm_set_anim_active(bool active) {
    if (active) {
        if (!g_anim_timer) {
            g_anim_timer = [NSTimer scheduledTimerWithTimeInterval:0.008 repeats:YES block:^(NSTimer *timer) {
                (void)timer;
                tm_on_tick();
            }];
        }
    } else {
        if (g_anim_timer) {
            [g_anim_timer invalidate];
            g_anim_timer = nil;
        }
    }
}

// ---------------------------------------------------------------------------
// Quad-building primitives called by Rust inside tm_on_draw()
// ---------------------------------------------------------------------------
static inline void unpack_rgba(uint32_t rgba, float *r, float *g, float *b, float *a) {
    *r = ((rgba >> 24) & 0xFF) / 255.0f;
    *g = ((rgba >> 16) & 0xFF) / 255.0f;
    *b = ((rgba >> 8) & 0xFF) / 255.0f;
    *a = (rgba & 0xFF) / 255.0f;
}

static inline void unpack_rgb(uint32_t rgb, float *r, float *g, float *b) {
    *r = ((rgb >> 16) & 0xFF) / 255.0f;
    *g = ((rgb >> 8) & 0xFF) / 255.0f;
    *b = (rgb & 0xFF) / 255.0f;
}

void tm_draw_rect(void *frame_ctx, double x, double y, double w, double h, uint32_t rgba) {
    if (w <= 0.0 || h <= 0.0 || (rgba & 0xFF) == 0) return;
    TmFrame *f = (TmFrame *)frame_ctx;
    TmQuad *q = frame_push(f);
    q->x = (float)x; q->y = (float)y; q->w = (float)w; q->h = (float)h;
    unpack_rgba(rgba, &q->r, &q->g, &q->b, &q->a);
}

void tm_draw_faded_divider(void *frame_ctx, double x, double y, double w, double h,
                           uint32_t rgba, double fade_start_px, double fade_end_px) {
    if (w <= 0.0 || h <= 0.0 || (rgba & 0xFF) == 0) return;
    TmFrame *f = (TmFrame *)frame_ctx;
    TmQuad *q = frame_push(f);
    q->x = (float)x; q->y = (float)y; q->w = (float)w; q->h = (float)h;
    q->fade_start = (float)fade_start_px;
    q->fade_end = (float)fade_end_px;
    unpack_rgba(rgba, &q->r, &q->g, &q->b, &q->a);
}

void tm_draw_rounded_rect(void *frame_ctx, double x, double y, double w, double h,
                          double radius, uint32_t fill_rgba, uint32_t stroke_rgba, double stroke_w) {
    if (w <= 0.0 || h <= 0.0) return;
    if ((fill_rgba & 0xFF) == 0 && (stroke_w <= 0.0 || (stroke_rgba & 0xFF) == 0)) return;
    TmFrame *f = (TmFrame *)frame_ctx;
    TmQuad *q = frame_push(f);
    q->x = (float)x; q->y = (float)y; q->w = (float)w; q->h = (float)h;
    q->radius = (float)radius;
    q->stroke_w = (float)stroke_w;
    unpack_rgba(fill_rgba, &q->r, &q->g, &q->b, &q->a);
    unpack_rgba(stroke_rgba, &q->sr, &q->sg, &q->sb, &q->sa);
}

double tm_measure_ui_text(const uint8_t *utf8, size_t len, bool bold) {
    if (!utf8 || len == 0) return 0.0;
    uint32_t style = bold ? 3 : 2;
    double w = 0.0;
    size_t i = 0;
    while (i < len) {
        uint32_t cp = 0;
        uint8_t c0 = utf8[i];
        if (c0 < 0x80) { cp = c0; i += 1; }
        else if ((c0 & 0xE0) == 0xC0 && i + 1 < len) {
            cp = ((c0 & 0x1F) << 6) | (utf8[i+1] & 0x3F); i += 2;
        } else if ((c0 & 0xF0) == 0xE0 && i + 2 < len) {
            cp = ((c0 & 0x0F) << 12) | ((utf8[i+1] & 0x3F) << 6) | (utf8[i+2] & 0x3F); i += 3;
        } else if ((c0 & 0xF8) == 0xF0 && i + 3 < len) {
            cp = ((c0 & 0x07) << 18) | ((utf8[i+1] & 0x3F) << 12) | ((utf8[i+2] & 0x3F) << 6) | (utf8[i+3] & 0x3F); i += 4;
        } else {
            i += 1; continue;
        }
        if (cp == 32) {
            w += 3.8;
        } else if (cp > 32) {
            AtlasEntry *ae = atlas_lookup_or_rasterize(cp, style);
            if (ae) w += ae->adv_pt;
        }
    }
    return w;
}

void tm_draw_ui_text(void *frame_ctx, const uint8_t *utf8, size_t len,
                     double x, double y, double max_w, double font_size, bool bold, uint32_t rgba) {
    (void)font_size;
    if (!utf8 || len == 0 || max_w <= 4.0) return;
    TmFrame *f = (TmFrame *)frame_ctx;
    float r, g, b, a;
    unpack_rgba(rgba, &r, &g, &b, &a);
    uint32_t style = bold ? 3 : 2;
    double cx = x;
    double limit = x + max_w;

    // Decode UTF-8 codepoints and emit proportional SF Pro Metal atlas glyph quads
    size_t i = 0;
    while (i < len) {
        uint32_t cp = 0;
        uint8_t c0 = utf8[i];
        if (c0 < 0x80) { cp = c0; i += 1; }
        else if ((c0 & 0xE0) == 0xC0 && i + 1 < len) {
            cp = ((c0 & 0x1F) << 6) | (utf8[i+1] & 0x3F); i += 2;
        } else if ((c0 & 0xF0) == 0xE0 && i + 2 < len) {
            cp = ((c0 & 0x0F) << 12) | ((utf8[i+1] & 0x3F) << 6) | (utf8[i+2] & 0x3F); i += 3;
        } else if ((c0 & 0xF8) == 0xF0 && i + 3 < len) {
            cp = ((c0 & 0x07) << 18) | ((utf8[i+1] & 0x3F) << 12) | ((utf8[i+2] & 0x3F) << 6) | (utf8[i+3] & 0x3F); i += 4;
        } else {
            i += 1; continue;
        }

        if (cp == 32) {
            cx += 3.8;
            if (cx >= limit) break;
            continue;
        }
        if (cp > 32) {
            AtlasEntry *ae = atlas_lookup_or_rasterize(cp, style);
            if (ae) {
                if (cx + ae->adv_pt > limit) break;
                TmQuad *q = frame_push(f);
                q->x = (float)cx;
                q->y = (float)y;
                q->w = ae->w_pt;
                q->h = ae->h_pt;
                q->u0 = ae->u0; q->v0 = ae->v0; q->u1 = ae->u1; q->v1 = ae->v1;
                q->r = r; q->g = g; q->b = b; q->a = a;
                cx += ae->adv_pt;
            }
        }
    }
}

/// Emits pixel-exact geometric Metal quads for Unicode Block Elements (U+2580..U+259F)
/// and Box Drawing characters (U+2500..U+257F) so pixel-art logos (like `agy`), progress bars,
/// and TUI borders align 100% seamlessly to the cell grid with zero gaps.
static bool emit_geometric_glyph(TmFrame *f, uint32_t cp, double x, double y, double cw, double ch,
                                 float r, float g, float b, float a) {
    #define EMIT_BOX(bx, by, bw, bh, ba) do { \
        TmQuad *q = frame_push(f); \
        q->x = (float)(bx); q->y = (float)(by); q->w = (float)(bw); q->h = (float)(bh); \
        q->r = r; q->g = g; q->b = b; q->a = (float)(ba); \
    } while (0)

    // Unicode Block Elements: U+2580..U+259F
    if (cp >= 0x2580 && cp <= 0x259F) {
        double hw = cw * 0.5;
        double hh = ch * 0.5;
        switch (cp) {
            case 0x2580: EMIT_BOX(x, y, cw, hh, a); return true; // ▀ upper half
            case 0x2581: EMIT_BOX(x, y + ch * 7.0/8.0, cw, ch * 1.0/8.0, a); return true; // ▁
            case 0x2582: EMIT_BOX(x, y + ch * 6.0/8.0, cw, ch * 2.0/8.0, a); return true; // ▂
            case 0x2583: EMIT_BOX(x, y + ch * 5.0/8.0, cw, ch * 3.0/8.0, a); return true; // ▃
            case 0x2584: EMIT_BOX(x, y + hh, cw, ch - hh, a); return true; // ▄ lower half
            case 0x2585: EMIT_BOX(x, y + ch * 3.0/8.0, cw, ch * 5.0/8.0, a); return true; // ▅
            case 0x2586: EMIT_BOX(x, y + ch * 2.0/8.0, cw, ch * 6.0/8.0, a); return true; // ▆
            case 0x2587: EMIT_BOX(x, y + ch * 1.0/8.0, cw, ch * 7.0/8.0, a); return true; // ▇
            case 0x2588: EMIT_BOX(x, y, cw, ch, a); return true; // █ full block
            case 0x2589: EMIT_BOX(x, y, cw * 7.0/8.0, ch, a); return true; // ▉
            case 0x258A: EMIT_BOX(x, y, cw * 6.0/8.0, ch, a); return true; // ▊
            case 0x258B: EMIT_BOX(x, y, cw * 5.0/8.0, ch, a); return true; // ▋
            case 0x258C: EMIT_BOX(x, y, hw, ch, a); return true; // ▌ left half
            case 0x258D: EMIT_BOX(x, y, cw * 3.0/8.0, ch, a); return true; // ▍
            case 0x258E: EMIT_BOX(x, y, cw * 2.0/8.0, ch, a); return true; // ▎
            case 0x258F: EMIT_BOX(x, y, cw * 1.0/8.0, ch, a); return true; // ▏
            case 0x2590: EMIT_BOX(x + hw, y, cw - hw, ch, a); return true; // ▐ right half
            case 0x2591: EMIT_BOX(x, y, cw, ch, a * 0.25f); return true; // ░ light shade
            case 0x2592: EMIT_BOX(x, y, cw, ch, a * 0.50f); return true; // ▒ medium shade
            case 0x2593: EMIT_BOX(x, y, cw, ch, a * 0.75f); return true; // ▓ dark shade
            case 0x2594: EMIT_BOX(x, y, cw, ch * 1.0/8.0, a); return true; // ▔ upper 1/8
            case 0x2595: EMIT_BOX(x + cw * 7.0/8.0, y, cw * 1.0/8.0, ch, a); return true; // ▕ right 1/8
            default: {
                // Quadrants U+2596..U+259F: bit 0=TL, 1=TR, 2=BL, 3=BR
                static const uint8_t qmask[10] = { 4, 8, 1, 13, 9, 7, 11, 2, 6, 14 };
                uint8_t m = qmask[cp - 0x2596];
                if (m & 1) EMIT_BOX(x, y, hw, hh, a);
                if (m & 2) EMIT_BOX(x + hw, y, cw - hw, hh, a);
                if (m & 4) EMIT_BOX(x, y + hh, hw, ch - hh, a);
                if (m & 8) EMIT_BOX(x + hw, y + hh, cw - hw, ch - hh, a);
                return true;
            }
        }
    }

    // Common Box Drawing lines & corners: seamless full-cell edges (no row/col gaps!)
    if (cp >= 0x2500 && cp <= 0x257F) {
        double cx = floor(x + cw * 0.5);
        double cy = floor(y + ch * 0.5);
        double t = 1.0;
        double ht = 2.0;
        switch (cp) {
            case 0x2500: EMIT_BOX(x, cy, cw, t, a); return true; // ─
            case 0x2501: EMIT_BOX(x, cy - 0.5, cw, ht, a); return true; // ━
            case 0x2502: EMIT_BOX(cx, y, t, ch, a); return true; // │
            case 0x2503: EMIT_BOX(cx - 0.5, y, ht, ch, a); return true; // ┃
            case 0x250C: case 0x256D: // ┌ ╭
                EMIT_BOX(cx, cy, (x + cw) - cx, t, a);
                EMIT_BOX(cx, cy, t, (y + ch) - cy, a);
                return true;
            case 0x2510: case 0x256E: // ┐ ╮
                EMIT_BOX(x, cy, cx - x + t, t, a);
                EMIT_BOX(cx, cy, t, (y + ch) - cy, a);
                return true;
            case 0x2514: case 0x2570: // └ ╰
                EMIT_BOX(cx, cy, (x + cw) - cx, t, a);
                EMIT_BOX(cx, y, t, cy - y + t, a);
                return true;
            case 0x2518: case 0x256F: // ┘ ╯
                EMIT_BOX(x, cy, cx - x + t, t, a);
                EMIT_BOX(cx, y, t, cy - y + t, a);
                return true;
            case 0x251C: // ├
                EMIT_BOX(cx, y, t, ch, a);
                EMIT_BOX(cx, cy, (x + cw) - cx, t, a);
                return true;
            case 0x2524: // ┤
                EMIT_BOX(cx, y, t, ch, a);
                EMIT_BOX(x, cy, cx - x + t, t, a);
                return true;
            case 0x252C: // ┬
                EMIT_BOX(x, cy, cw, t, a);
                EMIT_BOX(cx, cy, t, (y + ch) - cy, a);
                return true;
            case 0x2534: // ┴
                EMIT_BOX(x, cy, cw, t, a);
                EMIT_BOX(cx, y, t, cy - y + t, a);
                return true;
            case 0x253C: // ┼
                EMIT_BOX(x, cy, cw, t, a);
                EMIT_BOX(cx, y, t, ch, a);
                return true;
            default: break;
        }
    }

    #undef EMIT_BOX
    return false;
}

static id<MTLTexture> img_cache_get_or_load(
    uint64_t img_id,
    const uint8_t *path_ptr, size_t path_len,
    const uint8_t *data_ptr, size_t data_len,
    int max_px
) {
    if (!g_mtl_device || img_id == 0) return nil;
    g_img_lru_tick++;

    int empty_slot = -1;
    int lru_slot = 0;
    uint64_t lru_tick = UINT64_MAX;

    for (int i = 0; i < IMG_CACHE_CAP; i++) {
        if (g_img_cache[i].id == img_id && g_img_cache[i].tex != nil) {
            g_img_cache[i].last_used = g_img_lru_tick;
            return g_img_cache[i].tex;
        }
        if (g_img_cache[i].id == 0 && empty_slot < 0) {
            empty_slot = i;
        } else if (g_img_cache[i].id != 0 && g_img_cache[i].last_used < lru_tick) {
            lru_tick = g_img_cache[i].last_used;
            lru_slot = i;
        }
    }

    // Decode & downsample directly to display pixel size via ImageIO
    CGImageSourceRef src = NULL;
    if (path_ptr && path_len > 0) {
        NSString *p = [[NSString alloc] initWithBytes:path_ptr length:path_len encoding:NSUTF8StringEncoding];
        if (p) {
            NSURL *url = [NSURL fileURLWithPath:p];
            src = CGImageSourceCreateWithURL((__bridge CFURLRef)url, NULL);
        }
    } else if (data_ptr && data_len > 0) {
        NSData *d = [NSData dataWithBytesNoCopy:(void *)data_ptr length:data_len freeWhenDone:NO];
        src = CGImageSourceCreateWithData((__bridge CFDataRef)d, NULL);
    }
    if (!src) return nil;

    if (max_px < 32) max_px = 32;
    if (max_px > 1024) max_px = 1024;
    NSDictionary *opts = @{
        (__bridge NSString *)kCGImageSourceCreateThumbnailFromImageAlways: @YES,
        (__bridge NSString *)kCGImageSourceCreateThumbnailWithTransform: @YES,
        (__bridge NSString *)kCGImageSourceThumbnailMaxPixelSize: @(max_px),
        (__bridge NSString *)kCGImageSourceShouldCacheImmediately: @NO,
    };
    CGImageRef cgimg = CGImageSourceCreateThumbnailAtIndex(src, 0, (__bridge CFDictionaryRef)opts);
    CFRelease(src);
    if (!cgimg) return nil;

    size_t iw = CGImageGetWidth(cgimg);
    size_t ih = CGImageGetHeight(cgimg);
    if (iw == 0 || ih == 0) {
        CGImageRelease(cgimg);
        return nil;
    }

    size_t bpr = iw * 4;
    size_t total = bpr * ih;
    uint8_t *rgba = (uint8_t *)calloc(1, total);
    if (!rgba) {
        CGImageRelease(cgimg);
        return nil;
    }

    CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
    CGContextRef ctx = CGBitmapContextCreate(
        rgba, iw, ih, 8, bpr, cs,
        kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big
    );
    CGColorSpaceRelease(cs);
    if (!ctx) {
        free(rgba);
        CGImageRelease(cgimg);
        return nil;
    }
    CGContextDrawImage(ctx, CGRectMake(0, 0, (CGFloat)iw, (CGFloat)ih), cgimg);
    CGContextRelease(ctx);
    CGImageRelease(cgimg);

    MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm
                                                                                  width:iw
                                                                                 height:ih
                                                                              mipmapped:NO];
    td.usage = MTLTextureUsageShaderRead;
    td.storageMode = MTLStorageModeManaged;
    id<MTLTexture> tex = [g_mtl_device newTextureWithDescriptor:td];
    if (tex) {
        [tex replaceRegion:MTLRegionMake2D(0, 0, iw, ih) mipmapLevel:0 withBytes:rgba bytesPerRow:bpr];
    }
    free(rgba);
    if (!tex) return nil;

    // Evict LRU entries until within hard 16 MiB cap
    while (g_img_cache_bytes + total > IMG_CACHE_MAX_BYTES) {
        int victim = -1;
        uint64_t vt = UINT64_MAX;
        for (int i = 0; i < IMG_CACHE_CAP; i++) {
            if (g_img_cache[i].id != 0 && g_img_cache[i].last_used < vt) {
                vt = g_img_cache[i].last_used;
                victim = i;
            }
        }
        if (victim < 0) break;
        g_img_cache_bytes -= g_img_cache[victim].bytes;
        g_img_cache[victim].id = 0;
        g_img_cache[victim].bytes = 0;
        g_img_cache[victim].tex = nil;
        if (empty_slot < 0) empty_slot = victim;
    }

    int slot = (empty_slot >= 0) ? empty_slot : lru_slot;
    if (g_img_cache[slot].id != 0) {
        g_img_cache_bytes -= g_img_cache[slot].bytes;
    }
    g_img_cache[slot].id = img_id;
    g_img_cache[slot].last_used = g_img_lru_tick;
    g_img_cache[slot].bytes = total;
    g_img_cache[slot].tex = tex;
    g_img_cache_bytes += total;
    return tex;
}

void tm_draw_image(
    void *frame_ctx,
    uint64_t img_id,
    double x, double y, double w, double h,
    double clip_x, double clip_y, double clip_w, double clip_h,
    const uint8_t *path_ptr, size_t path_len,
    const uint8_t *data_ptr, size_t data_len
) {
    (void)frame_ctx;
    if (g_frame_img_count >= MAX_FRAME_IMGS || w <= 1.0 || h <= 1.0) return;
    int max_px = (int)ceil(fmax(w, h) * g_atlas_scale);
    id<MTLTexture> tex = img_cache_get_or_load(img_id, path_ptr, path_len, data_ptr, data_len, max_px);
    if (!tex) return;
    FrameImgDraw *d = &g_frame_imgs[g_frame_img_count++];
    d->x = (float)x;
    d->y = (float)y;
    d->w = (float)w;
    d->h = (float)h;
    d->clip_x = (float)clip_x;
    d->clip_y = (float)clip_y;
    d->clip_w = (float)clip_w;
    d->clip_h = (float)clip_h;
    d->tex = tex;
}

void tm_draw_cells(void *frame_ctx, const TmCell *cells, size_t cols, size_t rows,
                   double ox, double oy, double cw, double ch,
                   int32_t cur_row, int32_t cur_col, bool cur_vis, bool focused,
                   double text_alpha,
                   int32_t sel_r0, int32_t sel_c0, int32_t sel_r1, int32_t sel_c1) {
    if (!cells || cols == 0 || rows == 0) return;
    TmFrame *f = (TmFrame *)frame_ctx;
    bool has_sel = (sel_r0 >= 0 && sel_r1 >= 0);
    int64_t s0 = 0, s1 = 0;
    if (has_sel) {
        s0 = (int64_t)sel_r0 * (int64_t)cols + (int64_t)sel_c0;
        s1 = (int64_t)sel_r1 * (int64_t)cols + (int64_t)sel_c1;
        if (s0 > s1) { int64_t tmp = s0; s0 = s1; s1 = tmp; }
    }

    // 1. Cell backgrounds & selection
    for (size_t r = 0; r < rows; r++) {
        double ry = oy + r * ch;
        for (size_t c = 0; c < cols; c++) {
            const TmCell *cell = &cells[r * cols + c];
            uint32_t bg = (cell->flags & 16) ? cell->fg : cell->bg;
            bool in_sel = false;
            if (has_sel) {
                int64_t pos = (int64_t)r * (int64_t)cols + (int64_t)c;
                in_sel = (pos >= s0 && pos <= s1);
            }
            if (in_sel) {
                tm_draw_rect(frame_ctx, ox + c * cw, ry, cw, ch, 0x0A84FF59);
            } else if (bg != 0x101215) {
                TmQuad *q = frame_push(f);
                q->x = (float)(ox + c * cw); q->y = (float)ry;
                q->w = (float)cw; q->h = (float)ch;
                unpack_rgb(bg, &q->r, &q->g, &q->b);
                q->a = 1.0f;
            }
        }
    }

    // 2. Normal block/outline cursor (dimmed with text_alpha if unfocused)
    if (cur_vis && cur_row >= 0 && cur_row < (int32_t)rows && cur_col >= 0 && cur_col < (int32_t)cols) {
        double cx = ox + cur_col * cw;
        double cy = oy + cur_row * ch;
        if (focused) {
            tm_draw_rect(frame_ctx, cx, cy, cw, ch, 0xE6E8ECE6);
        } else {
            uint32_t a = (uint32_t)round(0.65 * text_alpha * 255.0);
            tm_draw_rounded_rect(frame_ctx, cx, cy, cw, ch, 0.0, 0, 0xE6E8EC00 | (a & 0xFF), 1.0);
        }
    }

    // 3. Instanced GPU glyph quads (text-only dimming via text_alpha!)
    float t_alpha = (float)text_alpha;
    for (size_t r = 0; r < rows; r++) {
        double ry = oy + r * ch;
        for (size_t c = 0; c < cols; c++) {
            const TmCell *cell = &cells[r * cols + c];
            uint32_t cp = cell->ch;
            if (cp <= 32) continue;

            bool is_cur = cur_vis && focused && ((int32_t)r == cur_row) && ((int32_t)c == cur_col);
            uint32_t fg = is_cur ? 0x101215 : ((cell->flags & 16) ? cell->bg : cell->fg);
            float alpha = ((cell->flags & 2) ? 0.58f : 1.0f) * t_alpha;
            uint32_t style = (cell->flags & 1) ? 1 : 0;

            float fr, fg_c, fb;
            unpack_rgb(fg, &fr, &fg_c, &fb);
            if (emit_geometric_glyph(f, cp, ox + c * cw, ry, cw, ch, fr, fg_c, fb, alpha)) {
                continue;
            }

            AtlasEntry *ae = atlas_lookup_or_rasterize(cp, style);
            if (ae) {
                TmQuad *q = frame_push(f);
                q->x = (float)(ox + c * cw);
                q->y = (float)ry;
                q->w = ae->w_pt;
                q->h = ae->h_pt;
                q->u0 = ae->u0; q->v0 = ae->v0; q->u1 = ae->u1; q->v1 = ae->v1;
                q->r = fr; q->g = fg_c; q->b = fb;
                q->a = alpha;
            }
            if (cell->flags & 8) {
                TmQuad *uq = frame_push(f);
                uq->x = (float)(ox + c * cw);
                uq->y = (float)(ry + g_ascent + 2.0);
                uq->w = (float)cw;
                uq->h = 1.0f;
                unpack_rgb(fg, &uq->r, &uq->g, &uq->b);
                uq->a = alpha;
            }
        }
    }
}

static NSMenuItem *make_menu_item(NSString *title, NSString *sf_sym, int32_t tag, BOOL enabled) {
    NSMenuItem *item = [[NSMenuItem alloc] initWithTitle:title
                                                  action:@selector(handleMenuItem:)
                                           keyEquivalent:@""];
    [item setTarget:g_menu_target];
    [item setTag:tag];
    [item setEnabled:enabled];
    if (@available(macOS 11.0, *)) {
        NSImage *img = [NSImage imageWithSystemSymbolName:sf_sym accessibilityDescription:nil];
        if (img) [item setImage:img];
    }
    return item;
}

void tm_show_context_menu(uint32_t win_id, uint32_t pane_id, double x, double y,
                          bool has_sel, bool in_split, bool read_only, bool multi_tab) {
    NSWindow *win = g_windows[@(win_id)];
    if (!win) return;
    NSView *view = [win contentView];
    g_menu_target.winId = win_id;
    g_menu_target.paneId = pane_id;

    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Terminal"];
    [menu setAutoenablesItems:NO];
    if (has_sel) [menu addItem:make_menu_item(@"Copy", @"doc.on.doc", 1, YES)];
    [menu addItem:make_menu_item(@"Paste", @"doc.on.clipboard", 2, !read_only)];
    [menu addItem:[NSMenuItem separatorItem]];

    [menu addItem:make_menu_item(@"Split Right", @"rectangle.righthalf.inset.filled", 3, YES)];
    [menu addItem:make_menu_item(@"Split Left", @"rectangle.lefthalf.inset.filled", 4, YES)];
    [menu addItem:make_menu_item(@"Split Down", @"rectangle.bottomhalf.inset.filled", 5, YES)];
    [menu addItem:make_menu_item(@"Split Up", @"rectangle.tophalf.inset.filled", 6, YES)];

    if (in_split) {
        [menu addItem:[NSMenuItem separatorItem]];
        [menu addItem:make_menu_item(@"Detach to Tab", @"arrow.up.right.square", 7, YES)];
        [menu addItem:make_menu_item(@"Close Split", @"xmark.square", 8, YES)];
    }

    [menu addItem:[NSMenuItem separatorItem]];
    [menu addItem:make_menu_item(@"Clear & Reset", @"arrow.clockwise", 9, YES)];
    [menu addItem:make_menu_item(read_only ? @"Unlock Input" : @"Lock Input (Read-Only)",
                                 read_only ? @"lock.open" : @"lock", 10, YES)];
    [menu addItem:make_menu_item(@"Pane Info…", @"info.circle", 11, YES)];

    [menu addItem:[NSMenuItem separatorItem]];
    [menu addItem:make_menu_item(@"Sessions…", @"rectangle.stack", 16, YES)];
    [menu addItem:make_menu_item(@"SSH Servers…", @"network", 17, YES)];
    [menu addItem:make_menu_item(@"Passwords…", @"key.fill", 18, YES)];

    [menu addItem:[NSMenuItem separatorItem]];
    [menu addItem:make_menu_item(@"New Tab", @"plus", 12, YES)];
    [menu addItem:make_menu_item(@"Rename Tab…", @"pencil", 13, YES)];
    if (in_split) {
        [menu addItem:make_menu_item(@"Rename Group Tab…", @"folder.badge.gearshape", 15, YES)];
    }
    if (multi_tab) [menu addItem:make_menu_item(@"Close Tab", @"xmark", 14, YES)];

    [menu popUpMenuPositioningItem:nil atLocation:NSMakePoint(x, y) inView:view];
}

static NSMenuItem *make_tab_menu_item(NSString *title, NSString *sf_sym, int32_t tag) {
    NSMenuItem *item = [[NSMenuItem alloc] initWithTitle:title
                                                  action:@selector(handleTabMenuItem:)
                                           keyEquivalent:@""];
    [item setTarget:g_menu_target];
    [item setTag:tag];
    [item setEnabled:YES];
    if (@available(macOS 11.0, *)) {
        NSImage *img = [NSImage imageWithSystemSymbolName:sf_sym accessibilityDescription:nil];
        if (img) [item setImage:img];
    }
    return item;
}

static NSImage *make_color_dot(uint32_t rgb) {
    NSSize sz = NSMakeSize(12.0, 12.0);
    NSImage *img = [NSImage imageWithSize:sz flipped:NO drawingHandler:^BOOL(NSRect dstRect) {
        (void)dstRect;
        CGFloat r = ((rgb >> 16) & 0xFF) / 255.0;
        CGFloat g = ((rgb >> 8) & 0xFF) / 255.0;
        CGFloat b = (rgb & 0xFF) / 255.0;
        [[NSColor colorWithSRGBRed:r green:g blue:b alpha:1.0] setFill];
        [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(1.5, 1.5, 9.0, 9.0)] fill];
        return YES;
    }];
    [img setTemplate:NO];
    return img;
}

static NSMenuItem *make_tab_color_submenu(void) {
    NSMenuItem *parent = [[NSMenuItem alloc] initWithTitle:@"Tab Color" action:nil keyEquivalent:@""];
    if (@available(macOS 11.0, *)) {
        NSImage *img = [NSImage imageWithSystemSymbolName:@"paintpalette" accessibilityDescription:nil];
        if (img) [parent setImage:img];
    }
    NSMenu *sub = [[NSMenu alloc] initWithTitle:@"Tab Color"];
    [sub setAutoenablesItems:NO];

    NSMenuItem *defItem = make_tab_menu_item(@"Default", @"circle.slash", 30);
    [sub addItem:defItem];
    [sub addItem:[NSMenuItem separatorItem]];

    struct { NSString *name; uint32_t rgb; int32_t tag; } palette[] = {
        { @"Blue",   0x0A84FF, 31 },
        { @"Purple", 0xBF5AF2, 32 },
        { @"Pink",   0xFF375F, 33 },
        { @"Red",    0xFF453A, 34 },
        { @"Orange", 0xFF9F0A, 35 },
        { @"Yellow", 0xFFD60A, 36 },
        { @"Green",  0x30D158, 37 },
        { @"Teal",   0x5AC8FA, 38 },
    };
    for (size_t i = 0; i < sizeof(palette) / sizeof(palette[0]); i++) {
        NSMenuItem *ci = [[NSMenuItem alloc] initWithTitle:palette[i].name
                                                    action:@selector(handleTabMenuItem:)
                                             keyEquivalent:@""];
        [ci setTarget:g_menu_target];
        [ci setTag:palette[i].tag];
        [ci setEnabled:YES];
        [ci setImage:make_color_dot(palette[i].rgb)];
        [sub addItem:ci];
    }
    [parent setSubmenu:sub];
    return parent;
}

void tm_show_tab_context_menu(uint32_t win_id, uint32_t tab_idx, uint32_t pane_id,
                              double x, double y, bool is_group, bool has_pane, bool multi_tab) {
    NSWindow *win = g_windows[@(win_id)];
    if (!win) return;
    NSView *view = [win contentView];
    g_menu_target.winId = win_id;
    g_menu_target.tabIdx = tab_idx;
    g_menu_target.paneId = pane_id;

    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Tab"];
    [menu setAutoenablesItems:NO];
    if (is_group) {
        if (has_pane) {
            [menu addItem:make_tab_menu_item(@"Rename Tab…", @"pencil", 21)];
        }
        [menu addItem:make_tab_menu_item(@"Rename Tab Group…", @"folder.badge.gearshape", 20)];
        [menu addItem:make_tab_color_submenu()];
        [menu addItem:[NSMenuItem separatorItem]];
        if (has_pane) {
            [menu addItem:make_tab_menu_item(@"Close Tile", @"xmark.square", 23)];
        }
        if (multi_tab) {
            [menu addItem:make_tab_menu_item(@"Close Tab Group", @"xmark", 22)];
        }
    } else {
        [menu addItem:make_tab_menu_item(@"Rename Tab…", @"pencil", 20)];
        [menu addItem:make_tab_color_submenu()];
        [menu addItem:[NSMenuItem separatorItem]];
        [menu addItem:make_tab_menu_item(@"New Tab", @"plus", 24)];
        if (multi_tab) {
            [menu addItem:make_tab_menu_item(@"Close Tab", @"xmark", 22)];
        }
    }
    [menu popUpMenuPositioningItem:nil atLocation:NSMakePoint(x, y) inView:view];
}

void tm_show_info_alert(uint32_t win_id, const char *title, const char *body) {
    NSAlert *alert = [[NSAlert alloc] init];
    [alert setMessageText:title ? [NSString stringWithUTF8String:title] : @"Pane Info"];
    [alert setInformativeText:body ? [NSString stringWithUTF8String:body] : @""];
    [alert addButtonWithTitle:@"OK"];
    NSWindow *win = g_windows[@(win_id)];
    if (win) [alert beginSheetModalForWindow:win completionHandler:nil];
    else [alert runModal];
}

@interface TmInlineRenameField : NSTextField <NSTextFieldDelegate>
@property (nonatomic, assign) uint32_t winId;
@property (nonatomic, assign) uint32_t tabIdx;
@property (nonatomic, assign) uint32_t paneId;
@property (nonatomic, assign) BOOL isPane;
@property (nonatomic, assign) BOOL finished;
@property (nonatomic, weak) NSView *containerView;
@end

@implementation TmInlineRenameField
- (void)commitAndDismiss:(BOOL)shouldCommit {
    if (self.finished) return;
    self.finished = YES;
    NSWindow *win = self.window;
    NSView *container = self.containerView ?: self;
    NSView *superv = container.superview;
    if (shouldCommit) {
        const char *s = [[self stringValue] UTF8String];
        tm_on_inline_rename_commit(self.winId, self.tabIdx, self.paneId, self.isPane,
                                   (const uint8_t *)(s ? s : ""), s ? strlen(s) : 0);
    }
    if (win && superv) {
        [win makeFirstResponder:superv];
    }
    // Smooth 110ms fade-out + slight shrink dismiss animation
    [NSAnimationContext runAnimationGroup:^(NSAnimationContext *ctx) {
        ctx.duration = 0.11;
        ctx.timingFunction = [CAMediaTimingFunction functionWithControlPoints:0.22f :1.0f :0.36f :1.0f];
        [[container animator] setAlphaValue:0.0];
    } completionHandler:^{
        [container removeFromSuperview];
    }];
}

- (BOOL)control:(NSControl *)control textView:(NSTextView *)textView doCommandBySelector:(SEL)commandSelector {
    (void)control; (void)textView;
    if (commandSelector == @selector(insertNewline:)) {
        [self commitAndDismiss:YES];
        return YES;
    }
    if (commandSelector == @selector(cancelOperation:)) {
        [self commitAndDismiss:NO];
        return YES;
    }
    return NO;
}

- (void)textDidEndEditing:(NSNotification *)notification {
    (void)notification;
    [self commitAndDismiss:YES];
}
@end

static TmInlineRenameField *g_inline_rename = nil;

void tm_begin_inline_rename(uint32_t win_id, uint32_t tab_idx, uint32_t pane_id, bool is_pane,
                            double x, double y, double w, double h, const char *current_title) {
    if (g_inline_rename) {
        [g_inline_rename commitAndDismiss:NO];
        g_inline_rename = nil;
    }
    NSWindow *win = g_windows[@(win_id)];
    if (!win) return;
    NSView *view = [win contentView];
    if (!view) return;

    bool large = (h >= 40.0);
    double fw = large ? fmin(fmax(w - 32.0, 180.0), 260.0) : fmax(w - 12.0, 56.0);
    double fh = large ? 32.0 : 22.0;
    double fx = round(x + (w - fw) * 0.5);
    double fy = round(y + (h - fh) * 0.5);

    // Rounded dark-glass container that cleanly vertically centers the 17px NSTextField inside it!
    NSView *container = [[NSView alloc] initWithFrame:NSMakeRect(fx, fy, fw, fh)];
    [container setWantsLayer:YES];
    container.layer.backgroundColor = [[NSColor colorWithSRGBRed:26.0/255.0 green:30.0/255.0 blue:37.0/255.0 alpha:0.98] CGColor];
    container.layer.cornerRadius = large ? 10.0 : 7.0;
    container.layer.borderWidth = 1.25;
    container.layer.borderColor = [[NSColor colorWithSRGBRed:10.0/255.0 green:132.0/255.0 blue:255.0/255.0 alpha:0.92] CGColor];
    if (large) {
        container.layer.shadowColor = [[NSColor blackColor] CGColor];
        container.layer.shadowOpacity = 0.45f;
        container.layer.shadowRadius = 14.0;
        container.layer.shadowOffset = CGSizeMake(0.0, -4.0);
    }

    double text_h = large ? 18.0 : 16.0;
    double text_y = floor((fh - text_h) * 0.5);
    TmInlineRenameField *tf = [[TmInlineRenameField alloc] initWithFrame:NSMakeRect(8.0, text_y, fw - 16.0, text_h)];
    tf.winId = win_id;
    tf.tabIdx = tab_idx;
    tf.paneId = pane_id;
    tf.isPane = is_pane;
    tf.containerView = container;
    tf.delegate = tf;
    [tf setBordered:NO];
    [tf setBezeled:NO];
    [tf setDrawsBackground:NO];
    [tf setTextColor:[NSColor colorWithSRGBRed:245.0/255.0 green:247.0/255.0 blue:250.0/255.0 alpha:1.0]];
    [tf setFont:[NSFont systemFontOfSize:(large ? 13.0 : 12.0) weight:NSFontWeightMedium]];
    [tf setAlignment:NSTextAlignmentCenter];
    [tf setFocusRingType:NSFocusRingTypeNone];
    [tf setStringValue:current_title ? [NSString stringWithUTF8String:current_title] : @""];

    [container addSubview:tf];
    [view addSubview:container];

    // Smooth 180ms Apple spring-out appear animation (opacity 0->1 + scale 0.90->1.0 + slide up 6px)
    CAMediaTimingFunction *ease = [CAMediaTimingFunction functionWithControlPoints:0.22f :1.0f :0.36f :1.0f];
    CABasicAnimation *fade = [CABasicAnimation animationWithKeyPath:@"opacity"];
    fade.fromValue = @(0.0);
    fade.toValue = @(1.0);

    CATransform3D fromT = CATransform3DMakeTranslation(fw * 0.5, fh * 0.5 + 6.0, 0.0);
    fromT = CATransform3DScale(fromT, 0.90, 0.90, 1.0);
    fromT = CATransform3DTranslate(fromT, -fw * 0.5, -fh * 0.5, 0.0);
    CABasicAnimation *scaleAnim = [CABasicAnimation animationWithKeyPath:@"transform"];
    scaleAnim.fromValue = [NSValue valueWithCATransform3D:fromT];
    scaleAnim.toValue = [NSValue valueWithCATransform3D:CATransform3DIdentity];

    CAAnimationGroup *group = [CAAnimationGroup animation];
    group.animations = @[fade, scaleAnim];
    group.duration = 0.18;
    group.timingFunction = ease;
    [container.layer addAnimation:group forKey:@"tm_appear"];

    [win makeFirstResponder:tf];
    NSText *editor = [win fieldEditor:YES forObject:tf];
    if (editor) {
        [editor selectAll:nil];
    }
    g_inline_rename = tf;
}

bool tm_prompt_rename_tab(uint32_t win_id, const char *current_title, char *out_buf, size_t out_cap) {
    (void)win_id;
    NSAlert *alert = [[NSAlert alloc] init];
    [alert setMessageText:@"Rename Tab"];
    [alert addButtonWithTitle:@"Rename"];
    [alert addButtonWithTitle:@"Cancel"];
    NSTextField *input = [[NSTextField alloc] initWithFrame:NSMakeRect(0, 0, 240, 24)];
    if (current_title) [input setStringValue:[NSString stringWithUTF8String:current_title]];
    [alert setAccessoryView:input];
    [[alert window] setInitialFirstResponder:input];
    if ([alert runModal] == NSAlertFirstButtonReturn) {
        const char *s = [[input stringValue] UTF8String];
        if (s && out_buf && out_cap > 1) {
            strncpy(out_buf, s, out_cap - 1);
            out_buf[out_cap - 1] = '\0';
            return true;
        }
    }
    return false;
}

void tm_clipboard_set(const uint8_t *utf8, size_t len) {
    if (!utf8 || len == 0) return;
    NSString *s = [[NSString alloc] initWithBytes:utf8 length:len encoding:NSUTF8StringEncoding];
    if (!s) return;
    NSPasteboard *pb = [NSPasteboard generalPasteboard];
    [pb clearContents];
    [pb setString:s forType:NSPasteboardTypeString];
}

size_t tm_clipboard_get(uint8_t *out_buf, size_t cap) {
    if (!out_buf || cap == 0) return 0;
    NSString *s = [[NSPasteboard generalPasteboard] stringForType:NSPasteboardTypeString];
    if (!s) return 0;
    const char *u = [s UTF8String];
    if (!u) return 0;
    size_t n = strlen(u);
    if (n > cap) n = cap;
    memcpy(out_buf, u, n);
    return n;
}

void tm_update_drag_preview(void) {
    NSPoint mouse = [NSEvent mouseLocation];
    double pw = 220.0, ph = 148.0;
    if (!g_drag_preview) {
        NSRect r = NSMakeRect(round(mouse.x - pw * 0.5), round(mouse.y - ph * 0.5), pw, ph);
        g_drag_preview = [[NSWindow alloc] initWithContentRect:r
                                                     styleMask:(NSWindowStyleMaskTitled | NSWindowStyleMaskFullSizeContentView)
                                                       backing:NSBackingStoreBuffered
                                                         defer:NO];
        [g_drag_preview setAppearance:[NSAppearance appearanceNamed:NSAppearanceNameDarkAqua]];
        [g_drag_preview setBackgroundColor:[NSColor colorWithSRGBRed:16.0/255.0 green:18.0/255.0 blue:21.0/255.0 alpha:0.94]];
        [g_drag_preview setTitlebarAppearsTransparent:YES];
        [g_drag_preview setTitleVisibility:NSWindowTitleVisible];
        [g_drag_preview setTitle:@"Termilyon"];
        [g_drag_preview setIgnoresMouseEvents:YES];
        [g_drag_preview setHasShadow:YES];
        [g_drag_preview setLevel:NSFloatingWindowLevel];
        [g_drag_preview setAlphaValue:0.90];
    }
    [g_drag_preview setFrameOrigin:NSMakePoint(round(mouse.x - pw * 0.5), round(mouse.y - ph * 0.5))];
    [g_drag_preview orderFront:nil];
}

void tm_hide_drag_preview(void) {
    if (g_drag_preview) [g_drag_preview orderOut:nil];
}

bool tm_hit_test_other_window(uint32_t src_win_id, uint32_t *out_win_id, double *out_x, double *out_y) {
    NSPoint mouse = [NSEvent mouseLocation];
    NSArray<NSWindow *> *ordered = [NSApp orderedWindows];
    for (NSWindow *win in ordered) {
        if (![win isVisible] || win == g_drag_preview) continue;
        NSView *cv = [win contentView];
        if (![cv isKindOfClass:[TermilyonCanvasView class]]) continue;
        TermilyonCanvasView *tv = (TermilyonCanvasView *)cv;
        if (tv.winId == src_win_id) continue;

        NSRect frame = [win frame];
        double sx = frame.origin.x;
        double sy = frame.origin.y;
        double sw = frame.size.width;
        double sh = frame.size.height;
        if (mouse.x >= sx && mouse.x <= sx + sw && mouse.y >= sy && mouse.y <= sy + sh) {
            double lx = mouse.x - sx;
            double ly = (sy + sh) - mouse.y;
            if (lx < 0.0) lx = 0.0;
            if (lx > sw) lx = sw;
            if (ly < 0.0) ly = 0.0;
            if (ly > sh) ly = sh;
            if (out_win_id) *out_win_id = tv.winId;
            if (out_x) *out_x = lx;
            if (out_y) *out_y = ly;
            return true;
        }
    }
    return false;
}

// -----------------------------------------------------------------------------
// Apple Keychain Password Store (Security.framework — zero plaintext on disk)
// -----------------------------------------------------------------------------

static NSString * const kTmKeychainService = @"io.termilyon.passwords";

bool tm_keychain_set(const uint8_t *label_ptr, size_t label_len,
                     const uint8_t *secret_ptr, size_t secret_len) {
    @autoreleasepool {
        if (!label_ptr || label_len == 0 || !secret_ptr || secret_len == 0) return false;
        NSString *acct = [[NSString alloc] initWithBytes:label_ptr length:label_len encoding:NSUTF8StringEncoding];
        NSData *data = [NSData dataWithBytes:secret_ptr length:secret_len];
        if (!acct || !data) return false;

        NSDictionary *delQuery = @{
            (__bridge id)kSecClass: (__bridge id)kSecClassGenericPassword,
            (__bridge id)kSecAttrService: kTmKeychainService,
            (__bridge id)kSecAttrAccount: acct,
        };
        SecItemDelete((__bridge CFDictionaryRef)delQuery);

        NSDictionary *addQuery = @{
            (__bridge id)kSecClass: (__bridge id)kSecClassGenericPassword,
            (__bridge id)kSecAttrService: kTmKeychainService,
            (__bridge id)kSecAttrAccount: acct,
            (__bridge id)kSecValueData: data,
            (__bridge id)kSecAttrAccessible: (__bridge id)kSecAttrAccessibleWhenUnlocked,
        };
        OSStatus st = SecItemAdd((__bridge CFDictionaryRef)addQuery, NULL);
        return st == errSecSuccess;
    }
}

size_t tm_keychain_get(const uint8_t *label_ptr, size_t label_len,
                       uint8_t *out_buf, size_t cap) {
    @autoreleasepool {
        if (!label_ptr || label_len == 0 || !out_buf || cap == 0) return 0;
        NSString *acct = [[NSString alloc] initWithBytes:label_ptr length:label_len encoding:NSUTF8StringEncoding];
        if (!acct) return 0;
        NSDictionary *query = @{
            (__bridge id)kSecClass: (__bridge id)kSecClassGenericPassword,
            (__bridge id)kSecAttrService: kTmKeychainService,
            (__bridge id)kSecAttrAccount: acct,
            (__bridge id)kSecReturnData: @YES,
            (__bridge id)kSecMatchLimit: (__bridge id)kSecMatchLimitOne,
        };
        CFTypeRef res = NULL;
        OSStatus st = SecItemCopyMatching((__bridge CFDictionaryRef)query, &res);
        if (st != errSecSuccess || !res) return 0;
        NSData *data = (__bridge_transfer NSData *)res;
        size_t n = data.length;
        if (n > cap) n = cap;
        memcpy(out_buf, data.bytes, n);
        return n;
    }
}

bool tm_keychain_delete(const uint8_t *label_ptr, size_t label_len) {
    @autoreleasepool {
        if (!label_ptr || label_len == 0) return false;
        NSString *acct = [[NSString alloc] initWithBytes:label_ptr length:label_len encoding:NSUTF8StringEncoding];
        if (!acct) return false;
        NSDictionary *query = @{
            (__bridge id)kSecClass: (__bridge id)kSecClassGenericPassword,
            (__bridge id)kSecAttrService: kTmKeychainService,
            (__bridge id)kSecAttrAccount: acct,
        };
        OSStatus st = SecItemDelete((__bridge CFDictionaryRef)query);
        return st == errSecSuccess || st == errSecItemNotFound;
    }
}

size_t tm_keychain_list(uint8_t *out_buf, size_t cap) {
    @autoreleasepool {
        if (!out_buf || cap == 0) return 0;
        NSDictionary *query = @{
            (__bridge id)kSecClass: (__bridge id)kSecClassGenericPassword,
            (__bridge id)kSecAttrService: kTmKeychainService,
            (__bridge id)kSecReturnAttributes: @YES,
            (__bridge id)kSecMatchLimit: (__bridge id)kSecMatchLimitAll,
        };
        CFTypeRef res = NULL;
        OSStatus st = SecItemCopyMatching((__bridge CFDictionaryRef)query, &res);
        if (st != errSecSuccess || !res) return 0;
        NSArray *items = (__bridge_transfer NSArray *)res;
        NSMutableArray<NSString *> *names = [NSMutableArray array];
        for (NSDictionary *d in items) {
            NSString *a = d[(__bridge id)kSecAttrAccount];
            if ([a isKindOfClass:[NSString class]] && a.length > 0) {
                [names addObject:a];
            }
        }
        [names sortUsingSelector:@selector(localizedCaseInsensitiveCompare:)];
        NSString *joined = [names componentsJoinedByString:@"\n"];
        const char *u = [joined UTF8String];
        if (!u) return 0;
        size_t n = strlen(u);
        if (n > cap) n = cap;
        memcpy(out_buf, u, n);
        return n;
    }
}

// -----------------------------------------------------------------------------
// Lazy Dark-Glass NSPanel for SSH Servers (mode 0) & Keychain Passwords (mode 1)
// Allocated on demand and fully released on close -> 0 KB idle RAM!
// -----------------------------------------------------------------------------

@interface TmManagerPanel : NSPanel
@property (nonatomic, copy) void (^onEscape)(void);
@end

@implementation TmManagerPanel
- (BOOL)canBecomeKeyWindow { return YES; }
- (void)cancelOperation:(id)sender {
    (void)sender;
    if (self.onEscape) self.onEscape();
}
@end

@interface TmManagerController : NSObject <NSWindowDelegate>
@property (nonatomic, strong) TmManagerPanel *panel;
@property (nonatomic, assign) uint32_t winId;
@property (nonatomic, assign) int32_t mode; // 0 = SSH, 1 = Passwords
@property (nonatomic, strong) NSView *listContainer;
@property (nonatomic, strong) NSTextField *fieldA;
@property (nonatomic, strong) NSTextField *fieldB;
@property (nonatomic, strong) NSTextField *fieldC;
@property (nonatomic, strong) NSTextField *fieldD;
@property (nonatomic, strong) NSSecureTextField *secretField;
@property (nonatomic, strong) NSMutableArray<NSArray<NSString *> *> *rows;
@end

static TmManagerController *g_manager_ctrl = nil;

static void tm_emit_mgr(uint32_t wid, int32_t act, NSString *a, NSString *b, NSString *c, NSString *d) {
    const char *ua = a ? [a UTF8String] : "";
    const char *ub = b ? [b UTF8String] : "";
    const char *uc = c ? [c UTF8String] : "";
    const char *ud = d ? [d UTF8String] : "";
    tm_on_manager_action(wid, act,
        (const uint8_t *)ua, strlen(ua),
        (const uint8_t *)ub, strlen(ub),
        (const uint8_t *)uc, strlen(uc),
        (const uint8_t *)ud, strlen(ud));
}

static NSTextField *tm_make_dark_field(NSRect frame, NSString *placeholder, BOOL secure) {
    NSTextField *tf = secure ? [[NSSecureTextField alloc] initWithFrame:frame]
                             : [[NSTextField alloc] initWithFrame:frame];
    tf.placeholderString = placeholder;
    tf.font = [NSFont systemFontOfSize:12.0 weight:NSFontWeightRegular];
    tf.textColor = [NSColor colorWithWhite:0.93 alpha:1.0];
    tf.backgroundColor = [NSColor colorWithSRGBRed:0.12 green:0.14 blue:0.17 alpha:0.95];
    tf.drawsBackground = YES;
    tf.bordered = YES;
    tf.bezeled = YES;
    tf.bezelStyle = NSTextFieldRoundedBezel;
    tf.focusRingType = NSFocusRingTypeExterior;
    return tf;
}

@implementation TmManagerController

- (void)closePanel {
    uint32_t wid = self.winId;
    if (self.panel) {
        [self.panel orderOut:nil];
        [self.panel close];
        self.panel = nil;
    }
    g_manager_ctrl = nil;
    NSWindow *parent = g_windows[@(wid)];
    if (parent) {
        [parent makeKeyAndOrderFront:nil];
    }
}

- (void)windowWillClose:(NSNotification *)notification {
    (void)notification;
    uint32_t wid = self.winId;
    self.panel = nil;
    g_manager_ctrl = nil;
    NSWindow *parent = g_windows[@(wid)];
    if (parent) {
        [parent makeKeyAndOrderFront:nil];
    }
}

- (void)rebuildRows:(NSString *)itemsTsv {
    for (NSView *sub in [self.listContainer.subviews copy]) {
        [sub removeFromSuperview];
    }
    self.rows = [NSMutableArray array];
    NSArray<NSString *> *lines = [itemsTsv componentsSeparatedByString:@"\n"];
    for (NSString *ln in lines) {
        if (ln.length == 0) continue;
        [self.rows addObject:[ln componentsSeparatedByString:@"\t"]];
    }

    CGFloat w = self.listContainer.bounds.size.width;
    CGFloat rowH = 38.0;
    CGFloat totalH = fmax(self.listContainer.superview.bounds.size.height, self.rows.count * rowH + 8.0);
    self.listContainer.frame = NSMakeRect(0, 0, w, totalH);

    if (self.rows.count == 0) {
        NSString *emptyMsg = (self.mode == 0)
            ? @"No saved SSH servers yet. Add one below."
            : @"No saved Keychain passwords yet. Add one below.";
        NSTextField *lbl = [NSTextField labelWithString:emptyMsg];
        lbl.font = [NSFont systemFontOfSize:12.5 weight:NSFontWeightRegular];
        lbl.textColor = [NSColor colorWithWhite:0.55 alpha:1.0];
        lbl.alignment = NSTextAlignmentCenter;
        lbl.frame = NSMakeRect(12, totalH - 96, w - 24, 22);
        [self.listContainer addSubview:lbl];
        return;
    }

    for (NSUInteger i = 0; i < self.rows.count; i++) {
        NSArray<NSString *> *cols = self.rows[i];
        CGFloat ry = totalH - (i + 1) * rowH - 4.0;
        NSView *row = [[NSView alloc] initWithFrame:NSMakeRect(8, ry, w - 16, rowH - 4.0)];
        row.wantsLayer = YES;
        row.layer.backgroundColor = [NSColor colorWithWhite:1.0 alpha:0.05].CGColor;
        row.layer.cornerRadius = 8.0;
        row.layer.borderWidth = 1.0;
        row.layer.borderColor = [NSColor colorWithWhite:1.0 alpha:0.08].CGColor;

        NSString *primary = cols.count > 0 ? cols[0] : @"";
        NSTextField *nameLbl = [NSTextField labelWithString:primary];
        nameLbl.font = [NSFont systemFontOfSize:12.5 weight:NSFontWeightSemibold];
        nameLbl.textColor = [NSColor colorWithWhite:0.93 alpha:1.0];
        nameLbl.lineBreakMode = NSLineBreakByTruncatingTail;

        if (self.mode == 0) {
            NSString *host = cols.count > 1 ? cols[1] : @"";
            NSString *user = cols.count > 2 ? cols[2] : @"";
            NSString *port = cols.count > 3 ? cols[3] : @"22";
            NSString *sub = user.length > 0
                ? [NSString stringWithFormat:@"%@@%@:%@", user, host, port]
                : [NSString stringWithFormat:@"%@:%@", host, port];
            nameLbl.frame = NSMakeRect(12, 16, w - 160, 16);
            NSTextField *subLbl = [NSTextField labelWithString:sub];
            subLbl.font = [NSFont monospacedSystemFontOfSize:10.5 weight:NSFontWeightRegular];
            subLbl.textColor = [NSColor colorWithWhite:0.58 alpha:1.0];
            subLbl.lineBreakMode = NSLineBreakByTruncatingTail;
            subLbl.frame = NSMakeRect(12, 2, w - 160, 14);
            [row addSubview:subLbl];
        } else {
            nameLbl.frame = NSMakeRect(12, 8, w - 160, 18);
        }
        [row addSubview:nameLbl];

        NSButton *actBtn = [NSButton buttonWithTitle:(self.mode == 0 ? @"Connect" : @"Send")
                                              target:self
                                              action:@selector(handleRowAction:)];
        actBtn.tag = (NSInteger)i;
        actBtn.bezelStyle = NSBezelStyleRounded;
        actBtn.controlSize = NSControlSizeSmall;
        actBtn.frame = NSMakeRect(w - 134, 6, 76, 22);
        [row addSubview:actBtn];

        NSButton *delBtn = [NSButton buttonWithTitle:@"×"
                                              target:self
                                              action:@selector(handleRowDelete:)];
        delBtn.tag = (NSInteger)i;
        delBtn.bezelStyle = NSBezelStyleRounded;
        delBtn.controlSize = NSControlSizeSmall;
        delBtn.frame = NSMakeRect(w - 52, 6, 28, 22);
        [row addSubview:delBtn];

        [self.listContainer addSubview:row];
    }
}

- (void)handleRowAction:(NSButton *)sender {
    NSUInteger idx = (NSUInteger)sender.tag;
    if (idx >= self.rows.count) return;
    NSArray<NSString *> *cols = self.rows[idx];
    uint32_t wid = self.winId;
    int32_t mode = self.mode;
    NSString *a = cols.count > 0 ? cols[0] : @"";
    NSString *b = cols.count > 1 ? cols[1] : @"";
    NSString *c = cols.count > 2 ? cols[2] : @"";
    NSString *d = cols.count > 3 ? cols[3] : @"22";
    [self closePanel];
    if (mode == 0) {
        tm_emit_mgr(wid, 1, a, b, c, d);
    } else {
        tm_emit_mgr(wid, 11, a, @"", @"", @"");
    }
}

- (void)handleRowDelete:(NSButton *)sender {
    NSUInteger idx = (NSUInteger)sender.tag;
    if (idx >= self.rows.count) return;
    NSString *name = self.rows[idx].count > 0 ? self.rows[idx][0] : @"";
    tm_emit_mgr(self.winId, self.mode == 0 ? 3 : 13, name, @"", @"", @"");
}

- (void)handleAdd:(id)sender {
    (void)sender;
    if (self.mode == 0) {
        NSString *name = [self.fieldA.stringValue stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
        NSString *host = [self.fieldB.stringValue stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
        NSString *user = [self.fieldC.stringValue stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
        NSString *port = [self.fieldD.stringValue stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
        if (host.length == 0) return;
        if (name.length == 0) name = host;
        if (port.length == 0) port = @"22";
        self.fieldA.stringValue = @"";
        self.fieldB.stringValue = @"";
        self.fieldC.stringValue = @"";
        self.fieldD.stringValue = @"22";
        tm_emit_mgr(self.winId, 2, name, host, user, port);
    } else {
        NSString *label = [self.fieldA.stringValue stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
        NSString *secret = self.secretField.stringValue;
        if (label.length == 0 || secret.length == 0) return;
        self.fieldA.stringValue = @"";
        self.secretField.stringValue = @"";
        tm_emit_mgr(self.winId, 12, label, secret, @"", @"");
    }
}

@end

void tm_show_manager_panel(uint32_t win_id, int32_t mode, const uint8_t *items_ptr, size_t items_len) {
    @autoreleasepool {
        NSString *tsv = (items_ptr && items_len > 0)
            ? [[NSString alloc] initWithBytes:items_ptr length:items_len encoding:NSUTF8StringEncoding]
            : @"";

        if (g_manager_ctrl && g_manager_ctrl.panel && g_manager_ctrl.mode == mode && g_manager_ctrl.winId == win_id) {
            [g_manager_ctrl rebuildRows:tsv];
            [g_manager_ctrl.panel makeKeyAndOrderFront:nil];
            return;
        }
        if (g_manager_ctrl) {
            [g_manager_ctrl closePanel];
        }

        NSWindow *parent = g_windows[@(win_id)];
        CGFloat pw = (mode == 0) ? 480.0 : 440.0;
        CGFloat ph = (mode == 0) ? 360.0 : 330.0;
        NSRect pf = parent ? [parent frame] : [[NSScreen mainScreen] visibleFrame];
        NSRect rect = NSMakeRect(
            round(pf.origin.x + (pf.size.width - pw) * 0.5),
            round(pf.origin.y + (pf.size.height - ph) * 0.5),
            pw, ph
        );

        TmManagerController *ctrl = [[TmManagerController alloc] init];
        ctrl.winId = win_id;
        ctrl.mode = mode;

        TmManagerPanel *panel = [[TmManagerPanel alloc]
            initWithContentRect:rect
                      styleMask:(NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskFullSizeContentView)
                        backing:NSBackingStoreBuffered
                          defer:NO];
        panel.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
        panel.titlebarAppearsTransparent = YES;
        panel.title = (mode == 0) ? @"SSH Servers" : @"Passwords (Apple Keychain)";
        panel.backgroundColor = [NSColor colorWithSRGBRed:16.0/255.0 green:18.0/255.0 blue:21.0/255.0 alpha:0.96];
        panel.floatingPanel = YES;
        panel.releasedWhenClosed = NO;
        panel.delegate = ctrl;
        __weak TmManagerController *wctrl = ctrl;
        panel.onEscape = ^{ [wctrl closePanel]; };

        NSVisualEffectView *bg = [[NSVisualEffectView alloc] initWithFrame:NSMakeRect(0, 0, pw, ph)];
        bg.material = NSVisualEffectMaterialHUDWindow;
        bg.blendingMode = NSVisualEffectBlendingModeBehindWindow;
        bg.state = NSVisualEffectStateActive;
        panel.contentView = bg;

        CGFloat formH = (mode == 0) ? 84.0 : 54.0;
        NSScrollView *scroll = [[NSScrollView alloc] initWithFrame:NSMakeRect(0, formH + 8, pw, ph - formH - 42)];
        scroll.drawsBackground = NO;
        scroll.hasVerticalScroller = YES;
        NSView *doc = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, pw, ph - formH - 42)];
        scroll.documentView = doc;
        [bg addSubview:scroll];
        ctrl.listContainer = doc;

        NSView *sep = [[NSView alloc] initWithFrame:NSMakeRect(12, formH + 2, pw - 24, 1)];
        sep.wantsLayer = YES;
        sep.layer.backgroundColor = [NSColor colorWithWhite:1.0 alpha:0.10].CGColor;
        [bg addSubview:sep];

        if (mode == 0) {
            ctrl.fieldA = tm_make_dark_field(NSMakeRect(12, 46, 140, 24), @"Name (e.g. Prod)", NO);
            ctrl.fieldB = tm_make_dark_field(NSMakeRect(158, 46, 200, 24), @"Host / IP", NO);
            ctrl.fieldC = tm_make_dark_field(NSMakeRect(12, 14, 140, 24), @"User (optional)", NO);
            ctrl.fieldD = tm_make_dark_field(NSMakeRect(158, 14, 70, 24), @"22", NO);
            ctrl.fieldD.stringValue = @"22";
            NSButton *addBtn = [NSButton buttonWithTitle:@"Add Server" target:ctrl action:@selector(handleAdd:)];
            addBtn.bezelStyle = NSBezelStyleRounded;
            addBtn.frame = NSMakeRect(pw - 112, 14, 100, 24);
            [bg addSubview:ctrl.fieldA];
            [bg addSubview:ctrl.fieldB];
            [bg addSubview:ctrl.fieldC];
            [bg addSubview:ctrl.fieldD];
            [bg addSubview:addBtn];
        } else {
            ctrl.fieldA = tm_make_dark_field(NSMakeRect(12, 16, 150, 24), @"Label (e.g. sudo)", NO);
            ctrl.secretField = (NSSecureTextField *)tm_make_dark_field(NSMakeRect(168, 16, 168, 24), @"Password / Passphrase", YES);
            NSButton *addBtn = [NSButton buttonWithTitle:@"Save" target:ctrl action:@selector(handleAdd:)];
            addBtn.bezelStyle = NSBezelStyleRounded;
            addBtn.frame = NSMakeRect(pw - 96, 16, 84, 24);
            [bg addSubview:ctrl.fieldA];
            [bg addSubview:ctrl.secretField];
            [bg addSubview:addBtn];
        }

        ctrl.panel = panel;
        g_manager_ctrl = ctrl;
        [ctrl rebuildRows:tsv];
        [panel makeKeyAndOrderFront:nil];
    }
}

// -----------------------------------------------------------------------------
// Lazy Dark-Glass Session Manager NSPanel with Visual To-Scale Split Preview
// Format of `payload`:
//   S\t<id>\t<name>\t<summary>\t<is_autosave(0|1)>
//   T\t<tab_idx>\t<is_active(0|1)>\t<tab_title>
//   P\t<rx>\t<ry>\t<rw>\t<rh>\t<folder>\t<cmd>\t<is_auto(0|1)>
// Actions emitted via tm_on_manager_action:
//   21 = Save current window as session (a = name)
//   22 = Restore selected session (a = id)
//   23 = Delete selected session (a = id)
// -----------------------------------------------------------------------------

@interface TmSessionTileModel : NSObject
@property (nonatomic, assign) double rx, ry, rw, rh;
@property (nonatomic, copy) NSString *folder;
@property (nonatomic, copy) NSString *cmd;
@property (nonatomic, assign) BOOL isAuto;
@end
@implementation TmSessionTileModel @end

@interface TmSessionTabModel : NSObject
@property (nonatomic, assign) BOOL isActive;
@property (nonatomic, copy) NSString *title;
@property (nonatomic, strong) NSMutableArray<TmSessionTileModel *> *tiles;
@end
@implementation TmSessionTabModel @end

@interface TmSessionEntryModel : NSObject
@property (nonatomic, copy) NSString *entryId;
@property (nonatomic, copy) NSString *name;
@property (nonatomic, copy) NSString *summary;
@property (nonatomic, assign) BOOL isAutosave;
@property (nonatomic, strong) NSMutableArray<TmSessionTabModel *> *tabs;
@end
@implementation TmSessionEntryModel @end

@interface TmSessionPreviewView : NSView
@property (nonatomic, strong) TmSessionEntryModel *entry;
@end

@implementation TmSessionPreviewView
- (BOOL)isFlipped { return YES; }

- (void)drawRect:(NSRect)dirtyRect {
    (void)dirtyRect;
    CGContextRef ctx = [[NSGraphicsContext currentContext] CGContext];
    if (!ctx) return;

    NSRect b = self.bounds;
    [[NSColor colorWithSRGBRed:16.0/255.0 green:18.0/255.0 blue:21.0/255.0 alpha:0.85] setFill];
    NSBezierPath *bgPath = [NSBezierPath bezierPathWithRoundedRect:b xRadius:10.0 yRadius:10.0];
    [bgPath fill];
    [[NSColor colorWithWhite:1.0 alpha:0.08] setStroke];
    [bgPath stroke];

    if (!self.entry || self.entry.tabs.count == 0) {
        NSDictionary *attrs = @{
            NSFontAttributeName: [NSFont systemFontOfSize:12.5 weight:NSFontWeightRegular],
            NSForegroundColorAttributeName: [NSColor colorWithWhite:0.50 alpha:1.0],
        };
        NSString *msg = @"Select a saved session to preview its tabs, splits, folders, and commands.";
        NSSize sz = [msg sizeWithAttributes:attrs];
        [msg drawInRect:NSMakeRect(16, (b.size.height - sz.height) * 0.5, b.size.width - 32, sz.height + 20) withAttributes:attrs];
        return;
    }

    NSDictionary *hdrAttrs = @{
        NSFontAttributeName: [NSFont systemFontOfSize:13.0 weight:NSFontWeightSemibold],
        NSForegroundColorAttributeName: [NSColor colorWithWhite:0.94 alpha:1.0],
    };
    NSDictionary *subAttrs = @{
        NSFontAttributeName: [NSFont systemFontOfSize:11.0 weight:NSFontWeightRegular],
        NSForegroundColorAttributeName: [NSColor colorWithWhite:0.58 alpha:1.0],
    };
    NSDictionary *tabAttrs = @{
        NSFontAttributeName: [NSFont systemFontOfSize:11.0 weight:NSFontWeightSemibold],
        NSForegroundColorAttributeName: [NSColor colorWithWhite:0.86 alpha:1.0],
    };
    NSDictionary *folderAttrs = @{
        NSFontAttributeName: [NSFont monospacedSystemFontOfSize:10.5 weight:NSFontWeightMedium],
        NSForegroundColorAttributeName: [NSColor colorWithWhite:0.88 alpha:1.0],
    };
    NSDictionary *cmdAttrs = @{
        NSFontAttributeName: [NSFont monospacedSystemFontOfSize:10.0 weight:NSFontWeightRegular],
        NSForegroundColorAttributeName: [NSColor colorWithSRGBRed:0.45 green:0.78 blue:1.0 alpha:0.95],
    };

    [self.entry.name drawAtPoint:NSMakePoint(14, 10) withAttributes:hdrAttrs];
    [self.entry.summary drawAtPoint:NSMakePoint(14, 28) withAttributes:subAttrs];

    CGFloat y = 50.0;
    CGFloat cardW = b.size.width - 28.0;
    NSUInteger nTabs = self.entry.tabs.count;
    CGFloat availH = b.size.height - y - 12.0;
    CGFloat cardH = fmin(118.0, fmax(68.0, (availH - (nTabs - 1) * 8.0) / (CGFloat)nTabs));

    for (NSUInteger ti = 0; ti < nTabs; ti++) {
        TmSessionTabModel *tab = self.entry.tabs[ti];
        if (y + cardH > b.size.height - 6.0) break;

        NSRect cardR = NSMakeRect(14, y, cardW, cardH);
        NSBezierPath *cp = [NSBezierPath bezierPathWithRoundedRect:cardR xRadius:8.0 yRadius:8.0];
        [[NSColor colorWithWhite:1.0 alpha:0.045] setFill];
        [cp fill];
        if (tab.isActive) {
            [[NSColor colorWithSRGBRed:10.0/255.0 green:132.0/255.0 blue:255.0/255.0 alpha:0.85] setStroke];
            [cp setLineWidth:1.4];
        } else {
            [[NSColor colorWithWhite:1.0 alpha:0.10] setStroke];
            [cp setLineWidth:1.0];
        }
        [cp stroke];

        NSString *tLbl = tab.title.length > 0 ? tab.title : [NSString stringWithFormat:@"Tab %lu", (unsigned long)(ti + 1)];
        [tLbl drawAtPoint:NSMakePoint(cardR.origin.x + 8, cardR.origin.y + 4) withAttributes:tabAttrs];
        if (tab.isActive) {
            NSDictionary *actAttrs = @{
                NSFontAttributeName: [NSFont systemFontOfSize:9.5 weight:NSFontWeightSemibold],
                NSForegroundColorAttributeName: [NSColor colorWithSRGBRed:10.0/255.0 green:132.0/255.0 blue:255.0/255.0 alpha:1.0],
            };
            [@"Active" drawAtPoint:NSMakePoint(NSMaxX(cardR) - 42, cardR.origin.y + 5) withAttributes:actAttrs];
        }

        NSRect area = NSMakeRect(cardR.origin.x + 6, cardR.origin.y + 22, cardR.size.width - 12, cardR.size.height - 28);
        for (TmSessionTileModel *tile in tab.tiles) {
            NSRect tr = NSMakeRect(
                area.origin.x + tile.rx * area.size.width + 2,
                area.origin.y + tile.ry * area.size.height + 2,
                fmax(24.0, tile.rw * area.size.width - 4),
                fmax(20.0, tile.rh * area.size.height - 4)
            );
            NSBezierPath *tp = [NSBezierPath bezierPathWithRoundedRect:tr xRadius:5.0 yRadius:5.0];
            [[NSColor colorWithSRGBRed:16.0/255.0 green:18.0/255.0 blue:21.0/255.0 alpha:0.96] setFill];
            [tp fill];
            [[NSColor colorWithWhite:1.0 alpha:0.12] setStroke];
            [tp setLineWidth:0.8];
            [tp stroke];

            NSString *fld = tile.folder.length > 0 ? tile.folder : @"~";
            [fld drawInRect:NSMakeRect(tr.origin.x + 6, tr.origin.y + 4, tr.size.width - 12, 14) withAttributes:folderAttrs];

            if (tile.cmd.length > 0 && tr.size.height >= 34) {
                [tile.cmd drawInRect:NSMakeRect(tr.origin.x + 6, tr.origin.y + 19, tr.size.width - 12, 13) withAttributes:cmdAttrs];
                if (tr.size.height >= 48) {
                    NSString *badge = tile.isAuto ? @"auto" : @"waits for Enter";
                    NSColor *bc = tile.isAuto
                        ? [NSColor colorWithSRGBRed:48.0/255.0 green:209.0/255.0 blue:88.0/255.0 alpha:1.0]
                        : [NSColor colorWithSRGBRed:255.0/255.0 green:159.0/255.0 blue:10.0/255.0 alpha:1.0];
                    NSDictionary *bAttrs = @{
                        NSFontAttributeName: [NSFont systemFontOfSize:9.0 weight:NSFontWeightSemibold],
                        NSForegroundColorAttributeName: bc,
                    };
                    NSSize bsz = [badge sizeWithAttributes:bAttrs];
                    NSRect br = NSMakeRect(tr.origin.x + 6, NSMaxY(tr) - 16, fmin(bsz.width + 10, tr.size.width - 12), 13);
                    [[bc colorWithAlphaComponent:0.16] setFill];
                    [[NSBezierPath bezierPathWithRoundedRect:br xRadius:6.0 yRadius:6.0] fill];
                    [badge drawAtPoint:NSMakePoint(br.origin.x + 5, br.origin.y + 1) withAttributes:bAttrs];
                }
            }
        }
        y += cardH + 8.0;
    }
}
@end

@interface TmSessionManagerController : NSObject <NSWindowDelegate>
@property (nonatomic, strong) TmManagerPanel *panel;
@property (nonatomic, assign) uint32_t winId;
@property (nonatomic, strong) NSView *listContainer;
@property (nonatomic, strong) TmSessionPreviewView *previewView;
@property (nonatomic, strong) NSTextField *nameField;
@property (nonatomic, strong) NSMutableArray<TmSessionEntryModel *> *entries;
@property (nonatomic, assign) NSInteger selectedIdx;
@end

static TmSessionManagerController *g_session_ctrl = nil;

@implementation TmSessionManagerController

- (void)closePanel {
    uint32_t wid = self.winId;
    if (self.panel) {
        [self.panel orderOut:nil];
        [self.panel close];
        self.panel = nil;
    }
    g_session_ctrl = nil;
    NSWindow *parent = g_windows[@(wid)];
    if (parent) [parent makeKeyAndOrderFront:nil];
}

- (void)windowWillClose:(NSNotification *)notification {
    (void)notification;
    uint32_t wid = self.winId;
    self.panel = nil;
    g_session_ctrl = nil;
    NSWindow *parent = g_windows[@(wid)];
    if (parent) [parent makeKeyAndOrderFront:nil];
}

- (void)parseAndReload:(NSString *)payload {
    self.entries = [NSMutableArray array];
    TmSessionEntryModel *curEntry = nil;
    TmSessionTabModel *curTab = nil;
    for (NSString *ln in [payload componentsSeparatedByString:@"\n"]) {
        if (ln.length == 0) continue;
        NSArray<NSString *> *p = [ln componentsSeparatedByString:@"\t"];
        if (p.count == 0) continue;
        NSString *tag = p[0];
        if ([tag isEqualToString:@"S"] && p.count >= 5) {
            curEntry = [[TmSessionEntryModel alloc] init];
            curEntry.entryId = p[1];
            curEntry.name = p[2];
            curEntry.summary = p[3];
            curEntry.isAutosave = [p[4] isEqualToString:@"1"];
            curEntry.tabs = [NSMutableArray array];
            [self.entries addObject:curEntry];
            curTab = nil;
        } else if ([tag isEqualToString:@"T"] && curEntry && p.count >= 4) {
            curTab = [[TmSessionTabModel alloc] init];
            curTab.isActive = [p[2] isEqualToString:@"1"];
            curTab.title = p[3];
            curTab.tiles = [NSMutableArray array];
            [curEntry.tabs addObject:curTab];
        } else if ([tag isEqualToString:@"P"] && curTab && p.count >= 8) {
            TmSessionTileModel *tile = [[TmSessionTileModel alloc] init];
            tile.rx = [p[1] doubleValue];
            tile.ry = [p[2] doubleValue];
            tile.rw = [p[3] doubleValue];
            tile.rh = [p[4] doubleValue];
            tile.folder = p[5];
            tile.cmd = p[6];
            tile.isAuto = [p[7] isEqualToString:@"1"];
            [curTab.tiles addObject:tile];
        }
    }
    if (self.entries.count == 0) {
        self.selectedIdx = -1;
    } else if (self.selectedIdx < 0 || self.selectedIdx >= (NSInteger)self.entries.count) {
        self.selectedIdx = 0;
    }
    [self rebuildList];
    [self syncPreview];
}

- (void)syncPreview {
    if (self.selectedIdx >= 0 && self.selectedIdx < (NSInteger)self.entries.count) {
        self.previewView.entry = self.entries[(NSUInteger)self.selectedIdx];
    } else {
        self.previewView.entry = nil;
    }
    [self.previewView setNeedsDisplay:YES];
}

- (void)rebuildList {
    for (NSView *sub in [self.listContainer.subviews copy]) {
        [sub removeFromSuperview];
    }
    CGFloat w = self.listContainer.bounds.size.width;
    CGFloat rowH = 44.0;
    CGFloat totalH = fmax(self.listContainer.superview.bounds.size.height, self.entries.count * rowH + 8.0);
    self.listContainer.frame = NSMakeRect(0, 0, w, totalH);

    if (self.entries.count == 0) {
        NSTextField *lbl = [NSTextField labelWithString:@"No saved sessions yet."];
        lbl.font = [NSFont systemFontOfSize:12.0];
        lbl.textColor = [NSColor colorWithWhite:0.52 alpha:1.0];
        lbl.alignment = NSTextAlignmentCenter;
        lbl.frame = NSMakeRect(8, totalH - 80, w - 16, 20);
        [self.listContainer addSubview:lbl];
        return;
    }

    for (NSUInteger i = 0; i < self.entries.count; i++) {
        TmSessionEntryModel *e = self.entries[i];
        BOOL sel = ((NSInteger)i == self.selectedIdx);
        CGFloat ry = totalH - (i + 1) * rowH - 4.0;

        NSButton *btn = [[NSButton alloc] initWithFrame:NSMakeRect(6, ry, w - 12, rowH - 4.0)];
        btn.title = @"";
        btn.bordered = NO;
        btn.wantsLayer = YES;
        btn.layer.cornerRadius = 8.0;
        btn.layer.backgroundColor = sel
            ? [NSColor colorWithSRGBRed:10.0/255.0 green:132.0/255.0 blue:255.0/255.0 alpha:0.26].CGColor
            : [NSColor colorWithWhite:1.0 alpha:0.04].CGColor;
        btn.layer.borderWidth = 1.0;
        btn.layer.borderColor = sel
            ? [NSColor colorWithSRGBRed:10.0/255.0 green:132.0/255.0 blue:255.0/255.0 alpha:0.85].CGColor
            : [NSColor colorWithWhite:1.0 alpha:0.07].CGColor;
        btn.tag = (NSInteger)i;
        btn.target = self;
        btn.action = @selector(handleSelectRow:);

        NSTextField *tLbl = [NSTextField labelWithString:e.name];
        tLbl.font = [NSFont systemFontOfSize:12.0 weight:NSFontWeightSemibold];
        tLbl.textColor = [NSColor colorWithWhite:0.94 alpha:1.0];
        tLbl.lineBreakMode = NSLineBreakByTruncatingTail;
        tLbl.frame = NSMakeRect(10, 5, w - 32, 16);
        [btn addSubview:tLbl];

        NSTextField *sLbl = [NSTextField labelWithString:e.summary];
        sLbl.font = [NSFont systemFontOfSize:10.5 weight:NSFontWeightRegular];
        sLbl.textColor = [NSColor colorWithWhite:0.58 alpha:1.0];
        sLbl.lineBreakMode = NSLineBreakByTruncatingTail;
        sLbl.frame = NSMakeRect(10, 21, w - 32, 14);
        [btn addSubview:sLbl];

        [self.listContainer addSubview:btn];
    }
}

- (void)handleSelectRow:(NSButton *)sender {
    self.selectedIdx = sender.tag;
    [self rebuildList];
    [self syncPreview];
}

- (void)handleSave:(id)sender {
    (void)sender;
    NSString *nm = [self.nameField.stringValue stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
    if (nm.length == 0) return;
    self.nameField.stringValue = @"";
    tm_emit_mgr(self.winId, 21, nm, @"", @"", @"");
}

- (void)handleRestore:(id)sender {
    (void)sender;
    if (self.selectedIdx < 0 || self.selectedIdx >= (NSInteger)self.entries.count) return;
    NSString *eid = self.entries[(NSUInteger)self.selectedIdx].entryId;
    uint32_t wid = self.winId;
    [self closePanel];
    tm_emit_mgr(wid, 22, eid, @"", @"", @"");
}

- (void)handleDelete:(id)sender {
    (void)sender;
    if (self.selectedIdx < 0 || self.selectedIdx >= (NSInteger)self.entries.count) return;
    NSString *eid = self.entries[(NSUInteger)self.selectedIdx].entryId;
    tm_emit_mgr(self.winId, 23, eid, @"", @"", @"");
}

@end

void tm_show_session_manager_panel(uint32_t win_id, const uint8_t *payload_ptr, size_t payload_len) {
    @autoreleasepool {
        NSString *payload = (payload_ptr && payload_len > 0)
            ? [[NSString alloc] initWithBytes:payload_ptr length:payload_len encoding:NSUTF8StringEncoding]
            : @"";

        if (g_session_ctrl && g_session_ctrl.panel && g_session_ctrl.winId == win_id) {
            [g_session_ctrl parseAndReload:payload];
            [g_session_ctrl.panel makeKeyAndOrderFront:nil];
            return;
        }
        if (g_session_ctrl) [g_session_ctrl closePanel];

        NSWindow *parent = g_windows[@(win_id)];
        CGFloat pw = 690.0, ph = 420.0;
        NSRect pf = parent ? [parent frame] : [[NSScreen mainScreen] visibleFrame];
        NSRect rect = NSMakeRect(
            round(pf.origin.x + (pf.size.width - pw) * 0.5),
            round(pf.origin.y + (pf.size.height - ph) * 0.5),
            pw, ph
        );

        TmSessionManagerController *ctrl = [[TmSessionManagerController alloc] init];
        ctrl.winId = win_id;
        ctrl.selectedIdx = 0;

        TmManagerPanel *panel = [[TmManagerPanel alloc]
            initWithContentRect:rect
                      styleMask:(NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskFullSizeContentView)
                        backing:NSBackingStoreBuffered
                          defer:NO];
        panel.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
        panel.titlebarAppearsTransparent = YES;
        panel.title = @"Sessions & Workspaces";
        panel.backgroundColor = [NSColor colorWithSRGBRed:16.0/255.0 green:18.0/255.0 blue:21.0/255.0 alpha:0.96];
        panel.floatingPanel = YES;
        panel.releasedWhenClosed = NO;
        panel.delegate = ctrl;
        __weak TmSessionManagerController *wctrl = ctrl;
        panel.onEscape = ^{ [wctrl closePanel]; };

        NSVisualEffectView *bg = [[NSVisualEffectView alloc] initWithFrame:NSMakeRect(0, 0, pw, ph)];
        bg.material = NSVisualEffectMaterialHUDWindow;
        bg.blendingMode = NSVisualEffectBlendingModeBehindWindow;
        bg.state = NSVisualEffectStateActive;
        panel.contentView = bg;

        CGFloat formH = 54.0;
        CGFloat listW = 240.0;
        CGFloat bodyY = formH + 8.0;
        CGFloat bodyH = ph - formH - 42.0;

        NSScrollView *scroll = [[NSScrollView alloc] initWithFrame:NSMakeRect(8, bodyY, listW, bodyH)];
        scroll.drawsBackground = NO;
        scroll.hasVerticalScroller = YES;
        NSView *doc = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, listW, bodyH)];
        scroll.documentView = doc;
        [bg addSubview:scroll];
        ctrl.listContainer = doc;

        TmSessionPreviewView *pv = [[TmSessionPreviewView alloc] initWithFrame:NSMakeRect(listW + 18, bodyY, pw - listW - 30, bodyH)];
        [bg addSubview:pv];
        ctrl.previewView = pv;

        NSView *sep = [[NSView alloc] initWithFrame:NSMakeRect(12, formH + 2, pw - 24, 1)];
        sep.wantsLayer = YES;
        sep.layer.backgroundColor = [NSColor colorWithWhite:1.0 alpha:0.10].CGColor;
        [bg addSubview:sep];

        ctrl.nameField = tm_make_dark_field(NSMakeRect(14, 16, 220, 24), @"Session name (e.g. Dev Workspace)", NO);
        NSButton *saveBtn = [NSButton buttonWithTitle:@"Save Current" target:ctrl action:@selector(handleSave:)];
        saveBtn.bezelStyle = NSBezelStyleRounded;
        saveBtn.frame = NSMakeRect(242, 16, 108, 24);

        NSButton *delBtn = [NSButton buttonWithTitle:@"Delete" target:ctrl action:@selector(handleDelete:)];
        delBtn.bezelStyle = NSBezelStyleRounded;
        delBtn.frame = NSMakeRect(pw - 188, 16, 76, 24);

        NSButton *resBtn = [NSButton buttonWithTitle:@"Restore" target:ctrl action:@selector(handleRestore:)];
        resBtn.bezelStyle = NSBezelStyleRounded;
        resBtn.keyEquivalent = @"\r";
        resBtn.frame = NSMakeRect(pw - 104, 16, 90, 24);

        [bg addSubview:ctrl.nameField];
        [bg addSubview:saveBtn];
        [bg addSubview:delBtn];
        [bg addSubview:resBtn];

        ctrl.panel = panel;
        g_session_ctrl = ctrl;
        [ctrl parseAndReload:payload];
        [panel makeKeyAndOrderFront:nil];
    }
}
