//go:build !unix

package smol

// On these hosts callers explicitly stop or delete the machines they own.
func installSignalCleanup() {}
