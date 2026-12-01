package smol

import (
	"path/filepath"
	"syscall"
)

func bindNative(path string) error {
	absolute, err := filepath.Abs(path)
	if err != nil {
		return err
	}
	lib, err := syscall.LoadLibrary(absolute)
	if err != nil {
		return err
	}
	registerNative(uintptr(lib))
	return nil
}
