package main

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"slices"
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
	// whose sandbox each upload and each download meant
	uploadedFor, downloadedFor []any
}

func newAppSandbox() *appSandbox {
	return &appSandbox{files: map[string][]byte{}, closed: []any{}, second: make(chan struct{})}
}

// idOf is the session id a function was given, nil for none.
func idOf(id *string) any {
	if id == nil {
		return nil
	}
	return *id
}

func (a *appSandbox) close(session types.SandboxSession) error {
	a.lock.Lock()
	defer a.lock.Unlock()
	a.closed = append(a.closed, idOf(session.SessionID))
	return nil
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
	case strings.Contains(command, "stop the work"):
		return types.SandboxCommandResult{}, isherrors.NewCancelledError("the work was stopped", isherrors.CancelledDetails{})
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
	if word := a.written(command); word != "" {
		return types.SandboxCommandResult{Output: fmt.Sprintf("\n%s %s\n%s end\n", mark, word, mark)}, nil
	}
	return types.SandboxCommandResult{Output: fmt.Sprintf("\n%s done 0 %d\n%s end\n%s", mark, len(said), mark, said)}, nil
}

var sandboxMove = regexp.MustCompile(`p='([^']*)'; t='([^']*)'`)

// written is the answer to the two scripts around the upload of a file that is written: nothing is at its path yet, and it is put there under its name.
func (a *appSandbox) written(command string) string {
	if moved := sandboxMove.FindStringSubmatch(command); moved != nil && strings.Contains(command, "say ok") {
		a.lock.Lock()
		defer a.lock.Unlock()
		a.files[moved[1]] = a.files[moved[2]]
		delete(a.files, moved[2])
		return "ok"
	}
	if strings.Contains(command, "say missing") {
		return "missing"
	}
	return ""
}

func (a *appSandbox) upload(request types.SandboxUpload) ([]types.SandboxFile, error) {
	a.lock.Lock()
	defer a.lock.Unlock()
	a.uploadedFor = append(a.uploadedFor, idOf(request.SessionID))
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
	a.downloadedFor = append(a.downloadedFor, idOf(request.SessionID))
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
	app := newAppSandbox()
	backend, err := ish.NewSandboxBackend(ish.SandboxBackendOptions{
		Execute: app.execute, UploadFiles: app.upload, DownloadFiles: app.download,
		WorkingDir: new("/work"), Close: app.close,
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
	if sandbox.RootDir != nil {
		out["root_dir"] = *sandbox.RootDir
	}
	first := sandbox.ExecuteAsync("wait for the second")
	if out["second"], err = sandbox.Execute("the second"); err != nil {
		return nil, err
	}
	if out["first"], err = first.Wait(); err != nil {
		return nil, err
	}
	asked := app.commandWith(0, "the second", "wait for")
	out["asked"] = map[string]any{"session_id": asked.SessionID, "timeout_given": asked.Timeout > 0}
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
	_, err = sandbox.Execute("stop the work")
	out["cancelled"] = sandboxFailure(err)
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
	_, err = agent("stop the work").Run("Build it.")
	out["agent_cancelled"] = sandboxFailure(err)["code"]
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

// containerSession: the folder of a session is mounted in its container, and its sandbox option has the one value of that.
func containerSession() (map[string]any, error) {
	folder, err := os.MkdirTemp("", "ish-container-session-")
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(folder)
	sandbox, err := ish.NewSandbox(ish.SandboxOptions{Container: &types.ContainerOptions{Image: "img:1", Engine: new(types.ContainerEnginePodman), MountWorkspace: new(true)}})
	if err != nil {
		return nil, err
	}
	defer sandbox.Close()
	agent := ish.Agent{Sandbox: sandbox, ModelHandler: func(types.HostModelRequest, *types.ModelChunks) (types.ModelResponse, error) {
		return types.ModelResponse{Content: new("done")}, nil
	}}
	_, refused := agent.StartSessionWith(types.AgentSessionOptions{Cwd: new(folder), Sandbox: new(types.SandboxModeOff)})
	session, err := agent.StartSessionWith(types.AgentSessionOptions{Cwd: new(folder), Sandbox: new(types.SandboxModeContainer)})
	if err != nil {
		return nil, err
	}
	defer session.Close()
	info, err := session.Info()
	if err != nil {
		return nil, err
	}
	state := info.Sandbox
	return map[string]any{
		"refused": sandboxFailure(refused)["code"], "mode": state.Mode, "files": state.Files, "network": state.Network,
		"backend": state.Backend, "write_roots": len(state.WriteRoots),
	}, nil
}

// sandboxSessions is an agent whose sandbox is an application's functions, asked in sessions over one store. The text of a prompt is the command (`write`
// and a path: the file) its model calls a tool with; the model then answers with what it was told of the call.
type sandboxSessions struct {
	app     *appSandbox
	backend *ish.SandboxBackend
	sandbox *ish.Sandbox
	store   *ish.Persistence
	agent   ish.Agent
	mark    string // a command that ran on this machine would leave this file
	names   map[any]any
	failed  error // the first call that failed and should not have
}

func newSandboxSessions(folder string, options ish.SandboxBackendOptions) (here *sandboxSessions, err error) {
	app := newAppSandbox()
	here = &sandboxSessions{app: app, mark: filepath.Join(folder, "ran-here"), names: map[any]any{nil: nil}}
	options.Execute, options.UploadFiles, options.DownloadFiles, options.Close, options.WorkingDir = app.execute, app.upload, app.download, app.close, new("/work")
	if here.backend, err = ish.NewSandboxBackend(options); err != nil {
		return nil, err
	}
	if here.sandbox, err = ish.NewSandbox(ish.SandboxOptions{Backend: here.backend}); err != nil {
		return nil, err
	}
	if here.store, err = ish.NewPersistence(ish.PersistenceOptions{Path: filepath.Join(folder, "sessions.db")}); err != nil {
		return nil, err
	}
	here.agent = ish.Agent{Sandbox: here.sandbox, Persistence: here.store, ModelHandler: here.answer}
	return here, nil
}

func (s *sandboxSessions) answer(request types.HostModelRequest, _ *types.ModelChunks) (types.ModelResponse, error) {
	last := request.Messages[len(request.Messages)-1]
	text := ""
	if last.Content != nil {
		for _, part := range *last.Content {
			if said, ok := part.(types.TextPart); ok {
				text += said.Text
			}
		}
	}
	if last.Role == "tool" {
		return types.ModelResponse{Content: &text}, nil
	}
	name, arguments := "bash", map[string]any{"command": text + "; echo x > '" + filepath.ToSlash(s.mark) + "'"}
	if path, writes := strings.CutPrefix(text, "write "); writes {
		name, arguments = "write", map[string]any{"path": path, "content": "kept"}
	}
	return types.ModelResponse{ToolCalls: new([]types.ToolCall{{ID: "call-1", Name: name, Arguments: arguments}})}, nil
}

// must keeps the first error of a call that should not fail.
func (s *sandboxSessions) must(err error) {
	if s.failed == nil {
		s.failed = err
	}
}

func (s *sandboxSessions) start(name string) (*ish.AgentSession, string, error) {
	session, err := s.agent.StartSessionWith(types.AgentSessionOptions{Mode: new(types.SessionModeAuto)})
	if err != nil {
		return nil, "", err
	}
	id, err := session.ID()
	s.names[id] = name
	return session, id, err
}

func (s *sandboxSessions) try(session *ish.AgentSession, text string) (any, error) {
	stream, err := session.Prompt(text)
	if err != nil {
		return nil, err
	}
	for _, err := range stream.Events() {
		if err != nil {
			return nil, err
		}
	}
	answer, err := stream.Result()
	return answer.Content, err
}

// ask is what the model said of the call it made for this prompt.
func (s *sandboxSessions) ask(session *ish.AgentSession, text string) any {
	said, err := s.try(session, text)
	s.must(err)
	return said
}

// who gives the ids the functions were given, under the names of the sessions here.
func (s *sandboxSessions) who(ids *[]any) []any {
	s.app.lock.Lock()
	defer s.app.lock.Unlock()
	out := []any{}
	for _, id := range *ids {
		name, known := s.names[id]
		if !known {
			name = "unknown"
		}
		out = append(out, name)
	}
	return out
}

func eachOnce(items []any) []any {
	out := []any{}
	for _, item := range items {
		if !slices.Contains(out, item) {
			out = append(out, item)
		}
	}
	return out
}

// ranFor is for whom the commands with this text ran, each once.
func (s *sandboxSessions) ranFor(text string) []any {
	ids := []any{}
	s.app.lock.Lock()
	for _, command := range s.app.asked {
		if strings.Contains(command.Command, text) {
			ids = append(ids, idOf(command.SessionID))
		}
	}
	s.app.lock.Unlock()
	return eachOnce(s.who(&ids))
}

func (s *sandboxSessions) ranForEach(texts ...string) map[string]any {
	out := map[string]any{}
	for _, text := range texts {
		out[text] = s.ranFor(text)
	}
	return out
}

func (s *sandboxSessions) ranHere() bool {
	_, err := os.Stat(s.mark)
	return err == nil
}

func (s *sandboxSessions) close() {
	s.must(s.sandbox.Close())
	s.must(s.backend.Close())
	s.must(s.store.Close())
}

// sessionsOfTheirOwn is `scope: "session"`, the default: each session is told apart by its id, and is closed with it.
func sessionsOfTheirOwn(folder string) (map[string]any, error) {
	here, err := newSandboxSessions(folder, ish.SandboxBackendOptions{})
	if err != nil {
		return nil, err
	}
	app := here.app
	one, oneID, err := here.start("one")
	if err != nil {
		return nil, err
	}
	two, twoID, err := here.start("two")
	if err != nil {
		return nil, err
	}
	out := map[string]any{"ids_differ": oneID != twoID}
	info, err := one.Info()
	here.must(err)
	state := info.Sandbox
	out["state"] = map[string]any{"mode": state.Mode, "backend": state.Backend, "files": state.Files, "network": state.Network}
	out["told"] = []any{here.ask(one, "first step"), here.ask(one, "next step"), here.ask(two, "other step")}
	out["ran_for"] = here.ranForEach("first step", "next step", "other step")
	here.ask(two, "write /work/two.txt")
	out["uploaded_for"] = eachOnce(here.who(&app.uploadedFor))
	app.lock.Lock()
	out["written"] = string(app.files["/work/two.txt"])
	app.downloadedFor = nil
	app.lock.Unlock()
	_, err = here.sandbox.DownloadFilesWith([]string{"/work/two.txt"}, types.SandboxDownloadFilesRequest{SessionID: new(oneID)})
	here.must(err)
	_, err = here.sandbox.ExecuteWith("asked directly", types.SandboxExecuteRequest{SessionID: new(twoID)})
	here.must(err)
	_, err = here.sandbox.Execute("outside a session")
	here.must(err)
	out["direct"] = map[string]any{"download": here.who(&app.downloadedFor), "execute": here.ranFor("asked directly"), "outside": here.ranFor("outside a session")}
	out["refused"] = here.ask(one, "refuse this")
	out["gone"] = here.ask(one, "lost the box")
	_, err = here.try(one, "no box today")
	out["unavailable"] = sandboxFailure(err)
	out["after_the_errors"] = here.ask(one, "step after")
	out["closed_before"] = here.who(&app.closed)
	here.must(one.Close())
	out["closed_with_one"] = here.who(&app.closed)
	_, err = here.sandbox.ExecuteWith("too late", types.SandboxExecuteRequest{SessionID: new(oneID)})
	out["closed_session"] = sandboxFailure(err)["code"]
	again, err := here.agent.LoadSession(oneID)
	if err != nil {
		return nil, err
	}
	out["loaded"] = here.ask(again, "loaded step")
	out["loaded_for"] = here.ranFor("loaded step")
	here.must(again.Close())
	here.must(two.Close())
	out["closed_with_both"] = here.who(&app.closed)
	here.close()
	out["closed_at_the_end"] = here.who(&app.closed)
	out["ran_on_this_machine"] = here.ranHere()
	return out, here.failed
}

// sandboxSharedBySessions is `scope: "shared"`: no session is told of, and none closes it.
func sandboxSharedBySessions(folder string) (map[string]any, error) {
	here, err := newSandboxSessions(folder, ish.SandboxBackendOptions{Scope: new(types.SandboxScopeShared)})
	if err != nil {
		return nil, err
	}
	one, _, err := here.start("one")
	if err != nil {
		return nil, err
	}
	two, _, err := here.start("two")
	if err != nil {
		return nil, err
	}
	here.ask(one, "first step")
	here.ask(two, "other step")
	here.ask(two, "write /work/two.txt")
	out := map[string]any{"ran_for": here.ranForEach("first step", "other step"), "uploaded_for": eachOnce(here.who(&here.app.uploadedFor))}
	here.must(one.Close())
	here.must(two.Close())
	out["closed_with_the_sessions"] = here.who(&here.app.closed)
	here.close()
	out["closed_at_the_end"] = here.who(&here.app.closed)
	out["ran_on_this_machine"] = here.ranHere()
	return out, here.failed
}

// simpleSandboxBackendSessions: an application's functions as the sandbox of sessions: whose sandbox each call means, when it is told that one is over, and
// what a failure becomes.
func simpleSandboxBackendSessions(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	out := map[string]any{}
	for scope, sessions := range map[string]func(string) (map[string]any, error){"session": sessionsOfTheirOwn, "shared": sandboxSharedBySessions} {
		folder := filepath.Join(simpleStorage(testCase), scope)
		if err := os.MkdirAll(folder, 0o755); err != nil {
			return nil, err
		}
		result, err := sessions(folder)
		if err != nil {
			return nil, err
		}
		out[scope] = result
	}
	return out, nil
}

// simpleSandboxContainerOptions: what a container is refused for before any engine is asked.
func simpleSandboxContainerOptions(_ *IshClient, _ map[string]any) (map[string]any, error) {
	refusal := func(options ish.SandboxOptions, container types.ContainerOptions) map[string]any {
		options.Container = &container
		_, err := ish.NewSandbox(options)
		return sandboxFailure(err)
	}
	session, err := containerSession()
	if err != nil {
		return nil, err
	}
	closed, err := ish.NewSandbox(ish.SandboxOptions{Network: new(false), Container: &types.ContainerOptions{Image: "img:1"}})
	if err != nil {
		return nil, err
	}
	if err := closed.Close(); err != nil {
		return nil, err
	}
	open, err := ish.NewSandbox(ish.SandboxOptions{Container: &types.ContainerOptions{Image: "img:1", Network: new(true)}})
	if err != nil {
		return nil, err
	}
	defer open.Close()
	_, refused := open.ExecuteWith("true", types.SandboxExecuteRequest{Network: new(false)})
	return map[string]any{
		"network_off_with_a_network": refusal(ish.SandboxOptions{Network: new(false)}, types.ContainerOptions{Image: "img:1", Network: new(true)}),
		"network_off_without_one":    "accepted",
		"command_network_off":        sandboxFailure(refused),
		"shared_workspace":           refusal(ish.SandboxOptions{}, types.ContainerOptions{Image: "img:1", Scope: new(types.SandboxScopeShared), MountWorkspace: new(true)}),
		"session":                    session,
		"with_root_dir":              refusal(ish.SandboxOptions{RootDir: new("/x")}, types.ContainerOptions{Image: "img:1"}),
		"with_folder_limit":          refusal(ish.SandboxOptions{MaxMemoryBytes: new(1)}, types.ContainerOptions{Image: "img:1"}),
		"key_in_environment":         refusal(ish.SandboxOptions{}, types.ContainerOptions{Image: "img:1", Environment: map[string]string{"OPENAI_API_KEY": "x"}}),
		"no_image":                   refusal(ish.SandboxOptions{}, types.ContainerOptions{}),
		"relative_working_dir":       refusal(ish.SandboxOptions{}, types.ContainerOptions{Image: "img:1", WorkingDir: new("work")}),
	}, nil
}
