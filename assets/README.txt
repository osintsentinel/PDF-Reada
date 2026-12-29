PDF-Reada
=========
A small, open source PDF viewer for Windows.
Source code and updates: https://github.com/osintsentinel/PDF-Reada


RUN IT
------
Double-click pdf-reada.exe. There is nothing to install and it needs no admin rights.
Keep pdfium.dll in the same folder as the .exe - the viewer can't start without it.

Open a PDF with Ctrl+O, by dragging it onto the window, or from File Explorer (below).
Each PDF opens in its own tab; click the x on a tab (or press Ctrl+W) to close it.
If PDF-Reada is already running, opening another PDF (from File Explorer, for instance)
adds a tab to that window and brings it to the front.
If another program rewrites the PDF you are reading, the page reloads by itself.

From a command prompt you can also choose where to start:
  pdf-reada.exe report.pdf -page 12 -zoom 150
  -zoom accepts a percentage (100 = actual size), fit-width, fit-page or actual.


MAKE IT YOUR DEFAULT PDF VIEWER
-------------------------------
1. Put this folder somewhere permanent, for example C:\Tools\PDF-Reada.
   (If you move or delete it later, Windows loses track of the app.)
2. In File Explorer, right-click any PDF and choose "Open with", then "Choose another app".
3. Scroll to the bottom of the list and choose "Choose an app on your PC"
   (Windows 10: "Look for another app on this PC"), then pick pdf-reada.exe.
4. Click "Always".

To undo it: Settings > Apps > Default apps > search for ".pdf" and pick another app.


"WINDOWS PROTECTED YOUR PC"
---------------------------
PDF-Reada is not code-signed yet, so Windows SmartScreen or your browser may warn about a
new, unrecognised program the first time. Click "More info", then "Run anyway".
To be sure your download is genuine, compare its SHA-256 with SHA256SUMS.txt on the
release page:  Get-FileHash .\PDF-Reada-<version>-windows-x64.zip -Algorithm SHA256


KEYS AND MOUSE
--------------
F1      About (versions and licences)
Ctrl+O  Open            Ctrl+P  Print           Ctrl+F  Find (Enter / Shift+Enter: next / previous)
Ctrl+C  Copy selection  Ctrl+A  Select all      Esc     Clear selection
Ctrl+[  Rotate left     Ctrl+]  Rotate right    Ctrl+0  Fit width
Ctrl+W  Close tab       Ctrl+Tab / Ctrl+Shift+Tab  Next / previous tab
Ctrl +/-  or Ctrl+mouse wheel  Zoom             Page Up / Page Down / Home / End  Move around
Ctrl+1  Actual size     Ctrl+2  Fit page        Ctrl+G  Go to page      Ctrl+B  Contents panel
Ctrl+6  One page        Ctrl+7  Two pages       Ctrl+8  Book view (cover alone)
F11 or F5  Full screen: Space / Enter / arrows / wheel / click go on, right-click goes back,
           Esc leaves

Links in a PDF can be clicked: page links jump, and web or mail links open in your browser.

Right-click anywhere on the page for a menu. Choose "Scroll" (drag the page to scroll) or
"Select text" (drag to select). Middle-mouse drag always scrolls.


WHAT IT DOESN'T DO
------------------
It is a viewer: no annotating, form filling, signing or editing. It keeps no settings,
history or cache, and it never connects to the internet.


LICENCES
--------
PDF-Reada is released under the MIT licence (LICENSE).
It includes the pdfium PDF engine and Rust libraries; their licences are in
THIRD_PARTY_NOTICES.txt and in the licenses folder.
