package main

import (
	"net/http"
	"os"
	"path/filepath"
	"strings"
)

// handleDownload serves release assets (launcher exe, manifest, game ROMs)
// from LIANJI_DOWNLOAD_DIR. http.ServeContent provides Content-Length, Range
// and If-Modified-Since for resumable client downloads. Directory listings are
// never exposed; only regular files beneath the configured root are served.
func (s *Server) handleDownload(w http.ResponseWriter, r *http.Request) {
	rel := strings.TrimPrefix(r.URL.Path, "/downloads/")
	if rel == "" || strings.HasSuffix(rel, "/") || strings.Contains(rel, "\\") || strings.Contains(rel, "..") {
		http.NotFound(w, r)
		return
	}
	clean := filepath.ToSlash(filepath.Clean(filepath.FromSlash(rel)))
	if clean != rel || strings.HasPrefix(clean, "../") || clean == ".." {
		http.NotFound(w, r)
		return
	}
	full := filepath.Join(s.cfg.DownloadDir, filepath.FromSlash(clean))
	f, err := os.Open(full)
	if err != nil {
		http.NotFound(w, r)
		return
	}
	defer f.Close()
	info, err := f.Stat()
	if err != nil || !info.Mode().IsRegular() {
		http.NotFound(w, r)
		return
	}
	switch strings.ToLower(filepath.Ext(full)) {
	case ".json":
		w.Header().Set("Content-Type", "application/json; charset=utf-8")
	case ".exe":
		w.Header().Set("Content-Type", "application/vnd.microsoft.portable-executable")
	default:
		w.Header().Set("Content-Type", "application/octet-stream")
	}
	w.Header().Set("Cache-Control", "public, max-age=300")
	http.ServeContent(w, r, info.Name(), info.ModTime(), f)
}
