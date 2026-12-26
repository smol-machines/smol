package smol

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"testing"
)

// Filesystems and volumes: the account API, a cloud machine that has both, and
// the local target refusing them.
func TestFilesystemsAndVolumes(t *testing.T) {
	isolateCloudEnv(t)
	var seen []string
	var create map[string]any
	const volume = `{"id":"vol-1","name":"pgdata","sizeGb":20,"status":"available","durability":"durable","createdAt":""}`
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		raw, _ := io.ReadAll(r.Body)
		reply := func(body string) {
			w.Header().Set("content-type", "application/json")
			_, _ = io.WriteString(w, body)
		}
		call := r.Method + " " + r.URL.RequestURI()
		if !strings.HasPrefix(r.URL.Path, "/v1/machines") {
			seen = append(seen, strings.TrimSpace(call+" "+string(raw)))
		}
		switch call {
		case "POST /v1/filesystems":
			w.WriteHeader(http.StatusCreated) // answered with no body
		case "GET /v1/filesystems":
			reply(`[{"name":"project","storedBytes":42,"retentionDays":30,"shared":true}]`)
		case "DELETE /v1/filesystems/project", "DELETE /v1/filesystems/project?force=true":
			w.WriteHeader(http.StatusAccepted)
		case "POST /v1/volumes", "GET /v1/volumes/vol-1":
			reply(volume)
		case "GET /v1/volumes":
			reply("[" + volume + "]")
		case "DELETE /v1/volumes/vol-1":
			w.WriteHeader(http.StatusNoContent)
		case "POST /v1/machines":
			_ = json.Unmarshal(raw, &create)
			reply(`{"id":"ms","name":"storage","state":"created"}`)
		case "GET /v1/machines/ms", "POST /v1/machines/ms/start":
			reply(`{"id":"ms","name":"storage","state":"started","ready":true}`)
		default:
			http.Error(w, "unavailable", http.StatusServiceUnavailable)
		}
	}))
	defer srv.Close()
	ctx := context.Background()
	conn := &ConnectOptions{Target: TargetCloud, BaseURL: srv.URL, APIKey: "smk_test"}
	ok := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}

	ok(CreateFilesystem(ctx, "project", conn, CreateFilesystemOptions{}))
	ok(CreateFilesystem(ctx, "notes", conn, CreateFilesystemOptions{SingleWriter: true}))
	filesystems, err := ListFilesystems(ctx, conn)
	ok(err)
	if want := []FilesystemInfo{{Name: "project", StoredBytes: 42, RetentionDays: 30, Shared: true}}; !reflect.DeepEqual(filesystems, want) {
		t.Fatalf("ListFilesystems = %+v", filesystems)
	}
	ok(DeleteFilesystem(ctx, "project", conn, DeleteFilesystemOptions{}))
	ok(DeleteFilesystem(ctx, "project", conn, DeleteFilesystemOptions{Force: true}))
	if DeleteFilesystem(ctx, "busy", conn, DeleteFilesystemOptions{}) == nil {
		t.Fatal("a refused delete must be an error")
	}
	created, err := CreateVolume(ctx, "pgdata", 20, conn)
	ok(err)
	volumes, err := ListVolumes(ctx, conn)
	ok(err)
	got, err := GetVolume(ctx, "vol-1", conn)
	ok(err)
	if created.Durability != "durable" || len(volumes) != 1 || volumes[0] != *created || *got != *created {
		t.Fatalf("volumes = %+v %+v %+v", created, volumes, got)
	}
	ok(DeleteVolume(ctx, "vol-1", conn))
	if want := []string{
		`POST /v1/filesystems {"name":"project","shared":true}`,
		`POST /v1/filesystems {"name":"notes","shared":false}`,
		"GET /v1/filesystems",
		"DELETE /v1/filesystems/project",
		"DELETE /v1/filesystems/project?force=true",
		"DELETE /v1/filesystems/busy", // once, though it failed
		`POST /v1/volumes {"backend":"mighty","name":"pgdata","sizeGb":20}`,
		"GET /v1/volumes",
		"GET /v1/volumes/vol-1",
		"DELETE /v1/volumes/vol-1",
	}; !reflect.DeepEqual(seen, want) {
		t.Fatalf("requests:\n%s", strings.Join(seen, "\n"))
	}

	cfg := MachineConfig{
		Image:       "alpine",
		Filesystems: []FilesystemMount{{Name: "project", MountPath: "/work"}, {Name: "notes", MountPath: "/notes", ReadOnly: true}},
		Volumes:     []VolumeMount{{Name: "pgdata", MountPath: "/data"}},
	}
	_, err = Create(ctx, cfg, conn)
	ok(err)
	mounts, _ := json.Marshal([]any{create["remoteMounts"], create["mounts"]})
	if want := `[[{"mountPath":"/work","readonly":false,"source":"fs://project"},{"mountPath":"/notes","readonly":true,"source":"fs://notes"}],[{"mountPath":"/data","readonly":false,"volume":"pgdata"}]]`; string(mounts) != want {
		t.Fatalf("mounts = %s", mounts)
	}

	for _, local := range []MachineConfig{{Filesystems: cfg.Filesystems}, {Volumes: cfg.Volumes}} {
		_, err := Create(ctx, local, &ConnectOptions{Target: TargetLocal})
		var smolErr *Error
		if !errors.As(err, &smolErr) || smolErr.Code != CodeNotSupported {
			t.Fatalf("the local target must refuse %+v, got %v", local, err)
		}
	}
}
