"""Regenerate the test-only, outline-less color glyph with fontTools."""
from pathlib import Path

from fontTools.fontBuilder import FontBuilder
from fontTools.pens.ttGlyphPen import TTGlyphPen
from fontTools.ttLib.tables.otTables import PaintFormat

font = FontBuilder(1000, isTTF=True)
font.font.recalcTimestamp = False
font.font["head"].created = font.font["head"].modified = 3800000000
names = [".notdef", "half", "emoji"]
font.setupGlyphOrder(names)
# GPUI requires 'm' when selecting a primary font on Linux.
font.setupCharacterMap({ord("m"): "half", ord("😀"): "emoji"})
pen = TTGlyphPen(None)
pen.moveTo((0, 0))
for point in [(0, 1000), (500, 1000), (500, 0)]:
    pen.lineTo(point)
pen.closePath()
font.setupGlyf({".notdef": TTGlyphPen(None).glyph(), "half": pen.glyph(), "emoji": TTGlyphPen(None).glyph()})
font.setupHorizontalMetrics({name: (1000, 0) for name in names})
font.setupHorizontalHeader(ascent=1000, descent=0)
font.setupNameTable({"familyName": "Paxri Test COLR", "styleName": "Regular", "psName": "PaxriTestCOLR"})
font.setupOS2(sTypoAscender=1000, usWinAscent=1000)
font.setupPost()
font.setupCPAL([[(1, 0, 0, 1), (0, 0, 1, 1)]])


def half(index, alpha):
    return {"Format": PaintFormat.PaintGlyph, "Glyph": "half",
            "Paint": {"Format": PaintFormat.PaintSolid, "PaletteIndex": index, "Alpha": alpha}}


right = {"Format": PaintFormat.PaintTranslate, "Paint": half(1, 0.5), "dx": 500, "dy": 0}
font.setupCOLR({"emoji": {"Format": PaintFormat.PaintColrLayers, "Layers": [half(0, 1), right]}},
               version=1, clipBoxes={"emoji": (0, 0, 1000, 1000)})
font.save(Path(__file__).with_suffix(".ttf"))
