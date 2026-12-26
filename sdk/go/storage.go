package smol

import (
	"context"
	"net/url"
)

// FilesystemMount mounts a filesystem of your account in a cloud machine.
type FilesystemMount struct {
	Name string
	// MountPath is an absolute path inside the machine.
	MountPath string
	ReadOnly  bool
}

// FilesystemInfo is a filesystem: files many machines and computers can use at
// once.
type FilesystemInfo struct {
	Name string `json:"name"`
	// StoredBytes counts earlier versions too.
	StoredBytes int64 `json:"storedBytes"`
	// RetentionDays is how long earlier versions are kept; 0 keeps them all.
	RetentionDays int `json:"retentionDays"`
	// Shared is whether many can write at once. Otherwise one does at a time.
	Shared bool `json:"shared"`
}

// CreateFilesystemOptions configures CreateFilesystem.
type CreateFilesystemOptions struct {
	// SingleWriter lets one machine or computer write at a time, rather than
	// many at once. It cannot be changed later.
	SingleWriter bool
}

// DeleteFilesystemOptions configures DeleteFilesystem.
type DeleteFilesystemOptions struct {
	// Force deletes it even while something is writing to it.
	Force bool
}

// VolumeMount attaches a volume of your account to a cloud machine.
type VolumeMount struct {
	Name string
	// MountPath is an absolute path inside the machine.
	MountPath string
	ReadOnly  bool
}

// VolumeInfo is a volume: a disk one machine uses at a time, kept when that
// machine is deleted.
type VolumeInfo struct {
	ID     string `json:"id"`
	Name   string `json:"name"`
	SizeGB int    `json:"sizeGb"`
	Status string `json:"status"`
	// Durability is "durable", or "ephemeral" for one lost with its host.
	Durability string `json:"durability"`
	CreatedAt  string `json:"createdAt"`
	// MachineID is the machine whose own disk this is; empty for a volume
	// created by name.
	MachineID string `json:"machineId,omitempty"`
}

// CreateFilesystem creates an empty filesystem: files that many cloud machines
// and computers can read and write at the same time. Each sees what the others
// write a few seconds later. Mount it with MachineConfig.Filesystems. Cloud
// only.
func CreateFilesystem(ctx context.Context, name string, conn *ConnectOptions, opts CreateFilesystemOptions) error {
	c, err := cloudConnFor(connOrZero(conn), "CreateFilesystem")
	if err != nil {
		return err
	}
	body := map[string]any{"name": name, "shared": !opts.SingleWriter}
	return cloudJSON(ctx, c, "POST", "/v1/filesystems", fetchOpts{json: body}, nil)
}

// ListFilesystems lists every filesystem in the account. Cloud only.
func ListFilesystems(ctx context.Context, conn *ConnectOptions) ([]FilesystemInfo, error) {
	c, err := cloudConnFor(connOrZero(conn), "ListFilesystems")
	if err != nil {
		return nil, err
	}
	var out []FilesystemInfo
	err = cloudJSON(ctx, c, "GET", "/v1/filesystems", fetchOpts{}, &out)
	return out, err
}

// DeleteFilesystem deletes a filesystem and its files. It is refused while
// something is writing to it, unless opts.Force. Cloud only.
func DeleteFilesystem(ctx context.Context, name string, conn *ConnectOptions, opts DeleteFilesystemOptions) error {
	c, err := cloudConnFor(connOrZero(conn), "DeleteFilesystem")
	if err != nil {
		return err
	}
	path := "/v1/filesystems/" + url.PathEscape(name)
	if opts.Force {
		path += "?force=true"
	}
	// Sent once: a repeat could delete a filesystem made again under the name.
	return cloudJSON(ctx, c, "DELETE", path, fetchOpts{}, nil)
}

// CreateVolume creates an empty volume: a disk that outlives the machine it is
// attached to, used by one machine at a time. Attach it with
// MachineConfig.Volumes. Cloud only.
func CreateVolume(ctx context.Context, name string, sizeGB int, conn *ConnectOptions) (*VolumeInfo, error) {
	c, err := cloudConnFor(connOrZero(conn), "CreateVolume")
	if err != nil {
		return nil, err
	}
	// The backend is named, so a service without durable volumes refuses rather
	// than handing back one that is lost with its host.
	body := map[string]any{"name": name, "sizeGb": sizeGB, "backend": "mighty"}
	var out VolumeInfo
	if err := cloudJSON(ctx, c, "POST", "/v1/volumes", fetchOpts{json: body}, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

// ListVolumes lists every volume in the account. Cloud only.
func ListVolumes(ctx context.Context, conn *ConnectOptions) ([]VolumeInfo, error) {
	c, err := cloudConnFor(connOrZero(conn), "ListVolumes")
	if err != nil {
		return nil, err
	}
	var out []VolumeInfo
	err = cloudJSON(ctx, c, "GET", "/v1/volumes", fetchOpts{}, &out)
	return out, err
}

// GetVolume returns one volume by id. Cloud only.
func GetVolume(ctx context.Context, id string, conn *ConnectOptions) (*VolumeInfo, error) {
	c, err := cloudConnFor(connOrZero(conn), "GetVolume")
	if err != nil {
		return nil, err
	}
	var out VolumeInfo
	if err := cloudJSON(ctx, c, "GET", "/v1/volumes/"+url.PathEscape(id), fetchOpts{}, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

// DeleteVolume deletes a volume and its data. It takes the id, not the name, so
// a name used again cannot delete the wrong one. Cloud only.
func DeleteVolume(ctx context.Context, id string, conn *ConnectOptions) error {
	c, err := cloudConnFor(connOrZero(conn), "DeleteVolume")
	if err != nil {
		return err
	}
	return cloudJSON(ctx, c, "DELETE", "/v1/volumes/"+url.PathEscape(id), fetchOpts{}, nil)
}
