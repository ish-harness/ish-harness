package main

import (
	"errors"
	"fmt"
	"regexp"
	"strings"
	"sync"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	isherrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

var sandboxMark = regexp.MustCompile("#ISH-[0-9A-Za-z_-]+")

// appSandbox is an application's sandbox without a machine behind it: files in a map, and commands answered as a shell would answer the text ish
// sends (its closing marks carry the id of the call).
type appSandbox struct {
	lock   sync.Mutex
	files  map[string][]byte
	asked  []types.SandboxCommand
	closed []any
	second chan struct{}
}

func (a *appSandbox) execute(request types.SandboxCommand) (types.SandboxCommandResult, error) {
	a.lock.Lock()
	a.asked = append(a.asked, request)
	a.lock.Unlock()
	command, said := request.Command, "ran in the app"
	switch {
	case strings.Contains(command, "refuse this"):
		return types.SandboxCommandResult{}, errors.New("the box is full")
	case strings.Contains(command, "no box today"):
		return types.SandboxCommandResult{}, isherrors.NewSandboxUnavailableError("there is no box", isherrors.SandboxUnavailableDetails{})
	case strings.Contains(command, "lost the box"):
		return types.SandboxCommandResult{}, isherrors.NewSandboxGoneError("the box is gone")
	case strings.Contains(command, "wait for the second"):
		select {
		case <-a.second:
			said = "both ran"
		case <-time.After(20 * time.Second):
			said = "alone"
		}
	case strings.Contains(command, "the second"):
		close(a.second)
	}
	mark := sandboxMark.FindString(command)
	return types.SandboxCommandResult{Output: fmt.Sprintf("\n%s done 0 %d\n%s end\n%s", mark, len(said), mark, said)}, nil
}

func (a *appSandbox) upload(request types.SandboxUpload) ([]types.SandboxFile, error) {
	a.lock.Lock()
	defer a.lock.Unlock()
	failed := []types.SandboxFile{}
	for _, file := range request.Files {
		if strings.HasPrefix(file.Path, "/locked/") {
			failed = append(failed, types.SandboxFile{Path: file.Path, Error: new(types.SandboxFileProblemPermissionDenied)})
		} else if file.Content != nil {
			a.files[file.Path] = *file.Content
		}
	}
	return failed, nil
}

func (a *appSandbox) download(request types.SandboxDownload) ([]types.SandboxFile, error) {
	a.lock.Lock()
	defer a.lock.Unlock()
	found := []types.SandboxFile{}
	for _, path := range request.Paths {
		if content, ok := a.files[path]; ok {
			found = append(found, types.SandboxFile{Path: path, Content: &content})
		} else {
			found = append(found, types.SandboxFile{Path: path, Error: new(types.SandboxFileProblemFileNotFound)})
		}
	}
	return found, nil
}

// commandWith is the first command from index `from` on that holds `text` and not `without`.
func (a *appSandbox) commandWith(from int, text, without string) *types.SandboxCommand {
	a.lock.Lock()
	defer a.lock.Unlock()
	for _, command := range a.asked[from:] {
		if strings.Contains(command.Command, text) && (without == "" || !strings.Contains(command.Command, without)) {
			return &command
		}
	}
	return nil
}

func shownFiles(files []types.SandboxFile) []any {
	out := []any{}
	for _, file := range files {
		one := map[string]any{"path": file.Path, "bytes": nil, "error": nil}
		if file.Content != nil {
			bytes := []any{}
			for _, b := range *file.Content {
				bytes = append(bytes, int(b))
			}
			one["bytes"] = bytes
		}
		if file.Error != nil {
			one["error"] = string(*file.Error)
		}
		out = append(out, one)
	}
	return out
}

func sandboxFailure(err error) map[string]any {
	if err == nil {
		return map[string]any{"code": nil, "message": nil}
	}
	message := err.Error()
	if ishErr, ok := errors.AsType[*isherrors.Error](err); ok {
		message = ishErr.Message()
	}
	return map[string]any{"code": errorCode(err), "message": message}
}

// simpleSandboxBackend: an application's functions as the sandbox of an agent's tools and of the application's own calls.
func simpleSandboxBackend(_ *IshClient, _ map[string]any) (map[string]any, error) {
	app := &appSandbox{files: map[string][]byte{}, closed: []any{}, second: make(chan struct{})}
	backend, err := ish.NewSandboxBackend(app.execute, app.upload, app.download, ish.SandboxBackendOptions{
		WorkingDir: "/work",
		CloseSession: func(session types.SandboxSession) error {
			app.lock.Lock()
			defer app.lock.Unlock()
			if session.SessionID == nil {
				app.closed = append(app.closed, nil)
			} else {
				app.closed = append(app.closed, *session.SessionID)
			}
			return nil
		},
	})
	if err != nil {
		return nil, err
	}
	sandbox, err := ish.NewSandbox(ish.SandboxOptions{Backend: backend})
	if err != nil {
		return nil, err
	}
	out := map[string]any{"root_dir": nil}
	if out["working_dir"], err = sandbox.WorkingDir(); err != nil {
		return nil, err
	}
	root, err := sandbox.RootDir()
	if err != nil {
		return nil, err
	}
	if root != nil {
		out["root_dir"] = *root
	}
	first := sandbox.ExecuteAsync("wait for the second")
	if out["second"], err = sandbox.Execute("the second"); err != nil {
		return nil, err
	}
	if out["first"], err = first.Wait(); err != nil {
		return nil, err
	}
	asked := app.commandWith(0, "the second", "wait for")
	out["asked"] = map[string]any{"environment": asked.Environment, "session_id": asked.SessionID, "timeout_given": asked.Timeout > 0}
	uploaded, err := sandbox.UploadFiles([]types.SandboxFile{{Path: "/work/a.bin", Content: new([]byte{0, 159, 255})}, {Path: "/locked/b", Content: new([]byte{})}})
	if err != nil {
		return nil, err
	}
	out["uploaded"] = shownFiles(uploaded)
	downloaded, err := sandbox.DownloadFiles([]string{"/work/none", "/work/a.bin"})
	if err != nil {
		return nil, err
	}
	out["downloaded"] = shownFiles(downloaded)
	_, err = sandbox.Execute("refuse this")
	out["failed"] = sandboxFailure(err)
	_, err = sandbox.Execute("no box today")
	out["unavailable"] = sandboxFailure(err)
	_, err = sandbox.Execute("lost the box")
	out["gone"] = sandboxFailure(err)
	_, err = sandbox.ExecuteWith("the second", types.SandboxExecuteRequest{SessionID: new("nobody")})
	out["unknown_session"] = sandboxFailure(err)["code"]

	app.lock.Lock()
	before := len(app.asked)
	app.lock.Unlock()
	agent := func(command string) ish.Agent {
		called := false
		return ish.Agent{Sandbox: sandbox, ModelHandler: func(types.HostModelRequest, *types.ModelChunks) (types.ModelResponse, error) {
			if called {
				return types.ModelResponse{Content: new("done")}, nil
			}
			called = true
			return types.ModelResponse{ToolCalls: new([]types.ToolCall{{ID: "call-1", Name: "bash", Arguments: map[string]any{"command": command}}})}, nil
		}}
	}
	answer, err := agent("build it").Run("Build it.")
	if err != nil {
		return nil, err
	}
	out["agent"] = answer.Content
	_, err = agent("no box today").Run("Build it.")
	out["agent_without_a_box"] = sandboxFailure(err)["code"]
	out["agent_ran_in_app"] = app.commandWith(before, "build it", "") != nil
	if err := backend.Close(); err != nil {
		return nil, err
	}
	if out["after_backend_close"], err = sandbox.Execute("still there"); err != nil {
		return nil, err
	}
	if err := sandbox.Close(); err != nil {
		return nil, err
	}
	app.lock.Lock()
	defer app.lock.Unlock()
	out["closed_sessions"] = app.closed
	return out, nil
}

// simpleSandboxContainerOptions: what a container is refused for before any engine is asked.
func simpleSandboxContainerOptions(_ *IshClient, _ map[string]any) (map[string]any, error) {
	refusal := func(options ish.SandboxOptions, container types.ContainerOptions) map[string]any {
		options.Container = &container
		_, err := ish.NewSandbox(options)
		return sandboxFailure(err)
	}
	return map[string]any{
		"with_root_dir":        refusal(ish.SandboxOptions{RootDir: new("/x")}, types.ContainerOptions{Image: "img:1"}),
		"with_folder_limit":    refusal(ish.SandboxOptions{MaxMemoryBytes: new(1)}, types.ContainerOptions{Image: "img:1"}),
		"key_in_environment":   refusal(ish.SandboxOptions{}, types.ContainerOptions{Image: "img:1", Environment: map[string]string{"OPENAI_API_KEY": "x"}}),
		"no_image":             refusal(ish.SandboxOptions{}, types.ContainerOptions{}),
		"relative_working_dir": refusal(ish.SandboxOptions{}, types.ContainerOptions{Image: "img:1", WorkingDir: "work"}),
	}, nil
}
