//go:build darwin || linux || windows

package smol

import "github.com/ebitengine/purego"

func registerNative(lib uintptr) {
	purego.RegisterLibFunc(&smolABIVersion, lib, "smol_abi_version")
	purego.RegisterLibFunc(&smolCall, lib, "smol_call")
	purego.RegisterLibFunc(&smolFreeString, lib, "smol_free_string")
	purego.RegisterLibFunc(&smolFreeBytes, lib, "smol_free_bytes")
}
