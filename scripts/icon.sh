#!/bin/sh
# Draws the icon of GDMon and makes the icon file for the Mac. Run it after changing anything
# here. It needs only what is on every Mac, and writes these to assets:
#
#   icon.svg         the icon, for 64 pixels and larger
#   icon-small.svg   for 16 and 32 pixels, where the small text could not be read
#   GDMon.icns       all sizes, for GDMon.app
#
# The icon: a red terminal window with a white "gd", whose round parts are watching eyes. Below
# it, a heartbeat line writes "mon". The canvas is 1024 x 1024, and the window fills 824 of it,
# as Apple suggests.
set -e
cd "$(dirname "$0")/.."
mkdir -p assets
cd assets

white='fill="none" stroke="#fff" stroke-linecap="round" stroke-linejoin="round"'
window='<rect x="100" y="100" width="824" height="824" rx="186"'
start="<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1024\" height=\"1024\" viewBox=\"0 0 1024 1024\">
<defs>
  <linearGradient id=\"red\" x1=\"0\" y1=\"0\" x2=\"0\" y2=\"1\"><stop offset=\"0\" stop-color=\"#F25B4E\"/><stop offset=\"1\" stop-color=\"#C5281C\"/></linearGradient>
  <clipPath id=\"window\">$window/></clipPath>
</defs>
$window fill=\"url(#red)\"/>"

cat > icon.svg <<EOF
$start
<!-- The bar of the window, with its three buttons -->
<rect x="100" y="100" width="824" height="176" fill="#000" opacity="0.14" clip-path="url(#window)"/>
<g fill="#FFD3CE"><circle cx="262" cy="192" r="25"/><circle cx="342" cy="192" r="25"/><circle cx="422" cy="192" r="25"/></g>
<!-- g, and the long d -->
<g $white stroke-width="56">
  <circle cx="336" cy="556" r="118"/><path d="M454 438V674A118 118 0 0 1 241.6 744.8"/>
  <circle cx="644" cy="556" r="118"/><path d="M762 336V674"/>
</g>
<!-- The eyes, and the light in them -->
<g fill="#202124"><circle cx="336" cy="556" r="50"/><circle cx="644" cy="556" r="50"/></g>
<g fill="#fff"><circle cx="352" cy="540" r="15"/><circle cx="660" cy="540" r="15"/></g>
<!-- The heartbeat, then m, o and n -->
<g $white stroke-width="18">
  <path d="M490 826H516L538 764L566 866L584 826H612"/>
  <path d="M612 770V826M612 791A16.1 21 0 0 1 644.2 791V826M644.2 791A16.1 21 0 0 1 676.4 791V826"/>
  <circle cx="736.4" cy="798" r="28"/>
  <path d="M796.4 770V826M796.4 791A19.6 21 0 0 1 835.6 791V826"/>
</g>
</svg>
EOF

cat > icon-small.svg <<EOF
$start
<!-- Only thicker letters with eyes -->
<g $white stroke-width="74">
  <circle cx="322" cy="500" r="130"/><path d="M452 370V630A130 130 0 0 1 218 708"/>
  <circle cx="662" cy="500" r="130"/><path d="M792 268V630"/>
</g>
<g fill="#202124"><circle cx="322" cy="500" r="56"/><circle cx="662" cy="500" r="56"/></g>
</svg>
EOF

temp=$(mktemp -d)
trap 'rm -rf "$temp"' EXIT
mkdir "$temp/GDMon.iconset"
for drawing in icon icon-small; do
    sips -s format png "$drawing.svg" --out "$temp/$drawing.png" > /dev/null
done

# picture PIXELS NAME
picture() {
    if [ "$1" -le 32 ]; then drawing=icon-small; else drawing=icon; fi
    sips -z "$1" "$1" "$temp/$drawing.png" --out "$temp/GDMon.iconset/icon_$2.png" > /dev/null
}
for size in 16 32 128 256 512; do
    picture $size ${size}x$size
    picture $((size * 2)) ${size}x$size@2x
done
iconutil -c icns "$temp/GDMon.iconset" -o GDMon.icns
echo "Made assets/icon.svg, assets/icon-small.svg and assets/GDMon.icns"
