package io.github.ishharness.internal;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.errors.IshError;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.lang.foreign.AddressLayout;
import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.nio.charset.StandardCharsets;
import java.nio.file.FileSystems;
import java.nio.file.Files;
import java.nio.file.LinkOption;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.nio.file.attribute.FileAttribute;
import java.nio.file.attribute.PosixFilePermission;
import java.nio.file.attribute.PosixFilePermissions;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HexFormat;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.stream.Stream;

/** Finds and loads the native library.
 * %%LOOKUP%% */
public final class Kernel {
  private static final String ENV = "ISH_NATIVE_LIBRARY";
%%TABLES%%
  private static Native loaded;

  private Kernel() {}

  /** The operating system key: macos, windows or linux. */
  private static String system() {
    String name = System.getProperty("os.name", "").toLowerCase(Locale.ROOT);
    return name.contains("mac") || name.contains("darwin") ? "macos" : name.contains("win") ? "windows" : "linux";
  }

  /** The package-relative path of the bundled copy for an operating system key and a processor name, if the table lists it. */
  public static Optional<String> bundledRelative(String system, String machine) {
    return Optional.ofNullable(BUNDLED.get(system + "-" + ARCHITECTURES.get(machine.toLowerCase(Locale.ROOT))));
  }

  private static Optional<String> text(String value) {
    if (value != null && value.indexOf(0) >= 0) {
      throw HostErrors.raise("nul_byte", Map.of(), null);
    }
    return Optional.ofNullable(value).map(Kernel::trimmed).filter(path -> !path.isEmpty());
  }

  /** The text without the characters of TRIMMED at its ends. */
  private static String trimmed(String value) {
    int start = leading(value);
    return value.substring(start, trailing(value, start));
  }

  /** How many characters of TRIMMED the text starts with. */
  private static int leading(String value) {
    int start = 0;
    while (start < value.length() && TRIMMED.indexOf(value.charAt(start)) >= 0) {
      start++;
    }
    return start;
  }

  /** Where the text ends once the characters of TRIMMED after `start` are left off. */
  private static int trailing(String value, int start) {
    int end = value.length();
    while (end > start && TRIMMED.indexOf(value.charAt(end - 1)) >= 0) {
      end--;
    }
    return end;
  }

  private static String mustBeFile(String path) {
    if (!new File(path).isFile()) {
      throw HostErrors.raise("library_not_found", Map.of("path", Wire.str(path)), null);
    }
    return path;
  }

  /** The bundled library extracted to a content-addressed file in the user's own cache folder (see extractBytesIn). */
  private static String extract(String resource) {
    try (InputStream input = Kernel.class.getResourceAsStream(resource)) {
      return extractBytes(resource.substring(resource.lastIndexOf('/') + 1), input.readAllBytes());
    } catch (IOException error) {
      throw HostErrors.raise("library_load_failed", Map.of("path", Wire.str(resource)), error);
    }
  }

  /** The library bytes extracted under the user's cache base ({@link #cacheBase}); answers the path of the file to load. The loader shares
   * that base with the core, so it is checked and never changed. A cache base that cannot be used (a read-only home, a folder others can
   * write, another user's folder, a link) is left as it is and the bytes go under the user's own folder in the temporary directory
   * ({@link #temporaryBase}); when that fails too, the failure is the cache base's. */
  public static String extractBytes(String name, byte[] bytes) throws IOException {
    String temporary = System.getProperty("java.io.tmpdir");
    String user = userTag();
    try {
      return extractBytesIn(cacheBase(System.getenv(), system(), temporary, user), true, name, bytes);
    } catch (IOException | RuntimeException error) {
      try {
        return extractBytesIn(temporaryBase(temporary, user), false, name, bytes);
      } catch (IOException | RuntimeException ignored) {
        throw error;
      }
    }
  }

  /** The per-user folder the bundled library is extracted under, chosen by the rules of the job supervisor's cache (ish-caps
   * jobs/embedded.rs): ISH_CACHE_DIR; LOCALAPPDATA on Windows; ~/Library/Caches on macOS; XDG_CACHE_HOME; ~/.cache; XDG_RUNTIME_DIR (each an
   * absolute path, with an ish folder added); else {@link #temporaryBase}. {@code system} is macos, windows or linux and {@code user} the
   * {@link #userTag}. */
  public static Path cacheBase(Map<String, String> environment, String system, String temporary, String user) {
    Optional<Path> home = absolute(environment.get("HOME"));
    Optional<Path> found = Stream.of(
            absolute(environment.get("ISH_CACHE_DIR")),
            absolute(environment.get("LOCALAPPDATA")).filter(root -> system.equals("windows")),
            home.filter(root -> system.equals("macos")).map(root -> Path.of(root.toString(), "Library", "Caches")),
            absolute(environment.get("XDG_CACHE_HOME")),
            home.map(root -> Path.of(root.toString(), ".cache")),
            absolute(environment.get("XDG_RUNTIME_DIR")))
        .flatMap(Optional::stream)
        .findFirst();
    return found.isPresent() ? Path.of(found.get().toString(), "ish") : temporaryBase(temporary, user);
  }

  /** {@code <temporary directory>/ish-<user>}: the user's own folder in the temporary directory, which may be shared (a Windows service can
   * have C:\Windows\Temp). The name only keeps users apart; what makes it safe is the check every folder passes: a folder another user made
   * first is refused, never used. */
  public static Path temporaryBase(String temporary, String user) {
    return Path.of(temporary, "ish-" + user);
  }

  /** The user's name for the temporary folder: the user id on Unix; on Windows the security identifier (SID) that owns this process's new
   * files, "" when it cannot be read (then no folder passes the check, so nothing is extracted). */
  public static String userTag() throws IOException {
    return posix() ? Long.toString(uid()) : Windows.owner();
  }

  /** The path when it is absolute; a relative location in the environment is ignored, as the XDG rules say. */
  private static Optional<Path> absolute(String value) {
    return Optional.ofNullable(value).filter(text -> !text.isEmpty()).map(Path::of).filter(Path::isAbsolute);
  }

  /** The library bytes at {@code <base>/native/<abi>-<sha256>/<name>} (targets/native_library.py EXTRACTION): the path depends only on the
   * content, so every JVM and every call gets the same file and nothing is created per process. Every folder on the path from the base
   * down, and the file, must be a real folder or file (a symbolic link, a Windows junction or any other reparse point is refused before
   * its owner is read) owned by the current user that no other user can write, or the extraction is refused (library_load_failed), because
   * another local user who controls a folder on the path could swap the file before it is loaded.
   *
   * <p>{@code shared} says the base is one the loader shares with the core (the cache base): it is created when missing and checked, and its
   * mode or access list is never changed ({@link #isOwned}). A base that is the loader's alone (the temporary base) and the native and
   * {@code <abi>-<sha256>} folders are created owner-only (0700) and, on Windows, locked to the owner when their access list allows anyone
   * else ({@link #isPrivate}).
   *
   * <p>The sha256 of the bytes is computed once, for the folder name. A file already there is reused when its bytes equal the bundled bytes
   * (a loaded Windows DLL can be neither replaced nor deleted); a missing, damaged or foreign one is written to a temporary file (0600) and
   * renamed into place (concurrent JVMs are safe: a lost race finds the same bytes already there). The answer is the file whose bytes were
   * compared last, in a folder only this user can change. */
  public static String extractBytesIn(Path base, boolean shared, String name, byte[] bytes) throws IOException {
    Path nativeFolder = Path.of(base.toString(), EXTRACTION_FOLDER);
    Path directory = Path.of(nativeFolder.toString(), Native.ABI_MAJOR + "." + Native.ABI_MINOR + "-" + digest(bytes));
    privateFolder(base, shared);
    privateFolder(nativeFolder, false);
    privateFolder(directory, false);
    Path library = Path.of(directory.toString(), name);
    if (!verified(library, bytes)) {
      publish(directory, library, bytes);
      if (!verified(library, bytes)) {
        throw HostErrors.raise("library_load_failed", Map.of("path", Wire.str(library.toString())), null);
      }
    }
    return library.toString();
  }

  private static boolean posix() {
    return FileSystems.getDefault().supportedFileAttributeViews().contains("posix");
  }

  /** Owner-only permissions for a new file or folder where the file system has Unix modes (none elsewhere). */
  private static FileAttribute<?>[] ownerOnly(String permissions) {
    return posix() ? new FileAttribute<?>[] {PosixFilePermissions.asFileAttribute(PosixFilePermissions.fromString(permissions))} : new FileAttribute<?>[0];
  }

  private static Long userId;

  /** The current user's id (Unix), asked once: see {@link #userId}. */
  private static synchronized long uid() throws IOException {
    if (userId == null) {
      userId = userId(libcUid(), Path.of(System.getProperty("java.io.tmpdir")));
    }
    return userId;
  }

  /** The user id: the C library's getuid when the JVM can call it (the same linker and native-access grant that load the library), else the
   * owner of a file this JVM creates in {@code probeFolder} (the user the files of this process belong to). Never a guess: when neither
   * answers, the extraction fails. */
  public static long userId(Optional<Long> fromLibc, Path probeFolder) throws IOException {
    return fromLibc.isPresent() ? fromLibc.get() : Integer.toUnsignedLong((Integer) probe(probeFolder, "unix:uid"));
  }

  /** getuid from the C library; empty when the default lookup lacks it or native access is refused. */
  private static Optional<Long> libcUid() {
    try {
      Linker linker = Linker.nativeLinker();
      MethodHandle getuid = linker.downcallHandle(linker.defaultLookup().find("getuid").orElseThrow(), FunctionDescriptor.of(ValueLayout.JAVA_INT));
      return Optional.of(Integer.toUnsignedLong((int) getuid.invokeExact()));
    } catch (Throwable error) {
      return Optional.empty();
    }
  }

  /** An attribute of a file this JVM creates (owner-only, a fresh random name) in the folder and deletes again. */
  private static Object probe(Path folder, String attribute) throws IOException {
    Path file = Files.createTempFile(folder, "ish-owner-", ".probe", ownerOnly("rw-------"));
    try {
      return Files.getAttribute(file, attribute, LinkOption.NOFOLLOW_LINKS);
    } finally {
      Files.deleteIfExists(file);
    }
  }

  /** Whether a file or folder that is the loader's alone belongs to the current user and no one else can change it: on Unix by owner and
   * mode; on Windows by owner and access list, the list being locked to the owner first when it allows anyone else ({@link Windows#mine}). */
  private static boolean isPrivate(Path path) throws IOException {
    return posix() ? ownedAndClosed(path) : Windows.mine(path);
  }

  /** Whether a folder the loader shares with the core belongs to the current user and no other user can write it; nothing is changed: on
   * Unix by owner and mode; on Windows by owner and access list, which may also allow the system's own accounts ({@link Windows#owned}). */
  private static boolean isOwned(Path path) throws IOException {
    return posix() ? ownedAndClosed(path) : Windows.owned(path);
  }

  /** Whether, without changing anything, a file or folder belongs to the current user and no one else can change it. */
  public static boolean ownerOnly(Path path) throws IOException {
    return posix() ? ownedAndClosed(path) : Windows.ownerOnly(path);
  }

  private static boolean ownedAndClosed(Path path) throws IOException {
    Object owner = Files.getAttribute(path, "unix:uid", LinkOption.NOFOLLOW_LINKS);
    Set<PosixFilePermission> permissions = Files.getPosixFilePermissions(path, LinkOption.NOFOLLOW_LINKS);
    return Long.valueOf(uid()).equals(owner instanceof Integer id ? Integer.toUnsignedLong(id) : null)
        && Collections.disjoint(permissions, Set.of(PosixFilePermission.GROUP_WRITE, PosixFilePermission.OTHERS_WRITE));
  }

  /** Creates the folder (and any missing parent) owner-only and checks it is a real folder of the current user that no one else can write:
   * {@link #isOwned} for a folder the loader shares, {@link #isPrivate} for one that is the loader's alone. */
  private static void privateFolder(Path folder, boolean shared) throws IOException {
    try {
      Files.createDirectories(folder, ownerOnly("rwx------"));
    } catch (IOException error) {
      throw HostErrors.raise("library_load_failed", Map.of("path", Wire.str(folder.toString())), error);
    }
    if (!Files.isDirectory(folder, LinkOption.NOFOLLOW_LINKS) || !passes(folder, shared)) {
      throw HostErrors.raise("library_load_failed", Map.of("path", Wire.str(folder.toString())), null);
    }
  }

  /** The check of a folder: {@link #isOwned} for one the loader shares (nothing is changed), {@link #isPrivate} for one that is the loader's
   * alone. Without following links a symbolic link is not a folder, but a Windows junction, like every other reparse point of a folder,
   * still is one: the Windows check refuses each before it reads an owner or an access list ({@link Windows#security}). */
  private static boolean passes(Path folder, boolean shared) throws IOException {
    return shared ? isOwned(folder) : isPrivate(folder);
  }

  private static String digest(byte[] bytes) {
    try {
      return HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(bytes));
    } catch (NoSuchAlgorithmException error) {
      throw HostErrors.raise("library_load_failed", Map.of("path", Wire.str("SHA-256")), error);
    }
  }

  /** Whether the library is a regular file of the current user that no one else can write and whose bytes are the bundled bytes (compared,
   * not hashed again: the one sha256 of a start is the folder name's). */
  private static boolean verified(Path library, byte[] bytes) {
    try {
      return Files.isRegularFile(library, LinkOption.NOFOLLOW_LINKS) && isPrivate(library) && Arrays.equals(Files.readAllBytes(library), bytes);
    } catch (IOException error) {
      return false;
    }
  }

  /** Writes the bytes beside the library (owner-only) and renames them into place. A file in the way that cannot be replaced directly is
   * deleted first; one that cannot be deleted (a loaded Windows DLL) is left to the caller's check. */
  private static void publish(Path directory, Path library, byte[] bytes) throws IOException {
    Path part = Files.createTempFile(directory, "part-", ".tmp", ownerOnly("rw-------"));
    try {
      Files.write(part, bytes);
      try {
        Files.move(part, library, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE);
      } catch (IOException first) {
        replaceAfterDelete(part, library);
      }
    } finally {
      Files.deleteIfExists(part);
    }
  }

  private static void replaceAfterDelete(Path part, Path library) {
    try {
      Files.deleteIfExists(library);
      Files.move(part, library, StandardCopyOption.ATOMIC_MOVE);
    } catch (IOException second) {
      // A loaded Windows DLL in the way, or another JVM placed the file meanwhile: the caller checks what is there.
    }
  }

  private static Optional<String> bundled() {
    return bundledRelative(system(), System.getProperty("os.arch", "")).map(relative -> "/" + relative).filter(resource -> Kernel.class.getResource(resource) != null).map(Kernel::extract);
  }

  /**
   * The library to load, always by its absolute path (never a bare name the system loader would search for): the file ISH_NATIVE_LIBRARY names
   * (an existing file), else the bundled copy, else library_not_found.
   */
  public static String locate(String configured) {
    Optional<String> found = text(configured).map(Kernel::mustBeFile).map(given -> Path.of(given).toAbsolutePath().toString()).or(Kernel::bundled);
    return found.orElseThrow(() -> HostErrors.raise("library_not_found", Map.of("path", Wire.str(FILES.get(system()))), null));
  }

  /** The library after Rust's ABI check; one that fails it is unloaded (its answer is already freed). */
  private static Native ready(Native library) {
    try {
      Wire.readEnvelope(library, library.abiCheck());
    } catch (RuntimeException | Error error) {
      library.unload();
      throw error;
    }
    return library;
  }

  /** The process's library, loaded and ABI-checked on first use (no client or options object opens it). */
  public static synchronized Native load() {
    if (loaded != null) {
      return loaded;
    }
    String found = locate(System.getenv(ENV));
    try {
      loaded = ready(posix() ? Native.open(found) : Windows.open(found));
    } catch (LinkageError | IllegalArgumentException | IllegalCallerException error) {
      // the system loader refused the file, or the JVM refuses this code native access (IllegalCallerException)
      throw HostErrors.raise("library_load_failed", Map.of("path", Wire.str(found)), error);
    }
    return loaded;
  }

  /** The Windows security calls behind the checks (advapi32 and kernel32, through the same linker and native-access grant that load the
   * library): the calls, constants and order of the Go loader's owner_windows.go, so both SDKs accept and lock the same folders. A call
   * that cannot be made (no such library: not Windows; native access refused) answers "no", never a guess. */
  private static final class Windows {
    private static final int TOKEN_QUERY = 0x8;
    private static final int TOKEN_USER = 1;
    private static final int TOKEN_OWNER = 4;
    private static final int SE_FILE_OBJECT = 1;
    private static final int OWNER_SECURITY_INFORMATION = 0x1;
    private static final int DACL_SECURITY_INFORMATION = 0x4;
    /** PROTECTED_DACL_SECURITY_INFORMATION: nothing is inherited from the parent. */
    private static final int PROTECTED_DACL_SECURITY_INFORMATION = 0x80000000;
    private static final int ACL_REVISION = 2;
    /** OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE. */
    private static final int INHERIT_TO_FILES_AND_FOLDERS = 0x3;
    private static final int FILE_ALL_ACCESS = 0x1F01FF;
    private static final byte ACCESS_ALLOWED_ACE_TYPE = 0;
    private static final byte ACCESS_DENIED_ACE_TYPE = 1;
    private static final int FILE_ATTRIBUTE_REPARSE_POINT = 0x400;
    /** LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS. */
    private static final int SAFE_SEARCH = %%WINDOWS_SEARCH%%;
    private static final int OWNER_ONLY_ACL_BYTES = 256;
    private static final long TOKEN_INFORMATION_BYTES = 512;
    private static final long SID_TEXT_BYTES = 512;
    private static final AddressLayout POINTER = ValueLayout.ADDRESS;
    private static final ValueLayout.OfInt INT = ValueLayout.JAVA_INT;
    private static final ValueLayout.OfShort SHORT = ValueLayout.JAVA_SHORT_UNALIGNED;

    /** The accounts a folder the loader shares may allow besides its owner and its user: the operating system's own. */
    private static final List<String> SYSTEM_ACCOUNTS = List.of(%%SYSTEM_ACCOUNTS%%);

    private Windows() {}

    /** The owner SID of a path, the SID of every entry of its access list that is not a deny entry, and whether it has a list at all (a
     * missing list allows everyone). */
    private record Security(String owner, List<String> allowed, boolean listed) {
      boolean allowsOnly(List<String> accounts) {
        return listed && allowed.stream().allMatch(sid -> !sid.isEmpty() && accounts.contains(sid));
      }
    }

    private interface Call<T> {
      T make() throws Throwable;
    }

    /** The answer of the calls, or {@code otherwise} when one of them cannot be made. */
    private static <T> T answer(Call<T> call, T otherwise) {
      try {
        return call.make();
      } catch (Throwable error) {
        return otherwise;
      }
    }

    /** advapi32 and kernel32, opened once, on first use: inside a call, so that a system without them answers "no". */
    private static final class Libraries {
      static final SymbolLookup ADVAPI32 = SymbolLookup.libraryLookup("advapi32", Arena.global());
      static final SymbolLookup KERNEL32 = SymbolLookup.libraryLookup("kernel32", Arena.global());

      private Libraries() {}
    }

    private static MethodHandle advapi32(String name, FunctionDescriptor descriptor) {
      return Linker.nativeLinker().downcallHandle(Libraries.ADVAPI32.find(name).orElseThrow(), descriptor);
    }

    private static MethodHandle kernel32(String name, FunctionDescriptor descriptor) {
      return Linker.nativeLinker().downcallHandle(Libraries.KERNEL32.find(name).orElseThrow(), descriptor);
    }

    /** Opens the library the way every loader does on Windows: with the safe search flags, so its dependencies are searched for in its
     * folder, the application's folder and the system folders only, never in the current folder or on PATH. The JVM's own load cannot
     * say the flags: the library is first opened with LoadLibraryExW and the flags, then loaded by the JVM, which finds it in the
     * process and searches for nothing; the first reference is released again. */
    static Native open(String path) {
      MemorySegment held = searched(path);
      try {
        return Native.open(path);
      } finally {
        answer(() -> (int) kernel32("FreeLibrary", FunctionDescriptor.of(INT, POINTER)).invokeExact(held), 0);
      }
    }

    /** The library, opened with LoadLibraryExW and the safe search flags. A refusal is library_load_failed; nothing else is tried. */
    private static MemorySegment searched(String path) {
      try (Arena arena = Arena.ofConfined()) {
        MemorySegment module = (MemorySegment) kernel32("LoadLibraryExW", FunctionDescriptor.of(POINTER, POINTER, POINTER, INT))
            .invokeExact(arena.allocateFrom(path, StandardCharsets.UTF_16LE), MemorySegment.NULL, SAFE_SEARCH);
        if (module.address() == 0) {
          throw HostErrors.raise("library_load_failed", Map.of("path", Wire.str(path)), null);
        }
        return module;
      } catch (RuntimeException | Error error) {
        throw error;
      } catch (Throwable error) {
        // a method handle declares Throwable, but a downcall raises no checked exception
        throw HostErrors.raise("library_load_failed", Map.of("path", Wire.str(path)), error);
      }
    }

    /** The SID that owns this process's new files and folders (the token's default owner), "" when it cannot be read. */
    static String owner() {
      return answer(() -> tokenSid(TOKEN_OWNER), "");
    }

    /** Whether a file or folder that is the loader's alone belongs to this process's owner and its access list allows that owner alone.
     * Windows folders carry access lists, not modes: one created in a shared temporary directory (C:\Windows\Temp) inherits entries that
     * let any user add files, so a path the owner has is first locked to the owner alone (a protected list with one entry, inherited by
     * what is created inside); one another account owns is refused and left alone. */
    static boolean mine(Path path) {
      return answer(() -> ownerOnly(path) || (!owner().isEmpty() && security(path).owner().equals(owner()) && locked(path, owner())), false);
    }

    /** Whether, without changing anything, a folder the loader shares with the core belongs to this process's owner and its access list
     * allows only that owner, the account the process runs as and the system's own accounts. The list is never rewritten: the core's
     * supervisor cache lives in the same folder. */
    static boolean owned(Path path) {
      return answer(() -> {
        List<String> accounts = new ArrayList<>(SYSTEM_ACCOUNTS);
        accounts.addAll(List.of(owner(), tokenSid(TOKEN_USER)));
        Security found = security(path);
        return found.owner().equals(owner()) && found.allowsOnly(accounts);
      }, false);
    }

    /** Whether, without changing anything, a file or folder belongs to this process's owner and its access list allows that owner alone. */
    static boolean ownerOnly(Path path) {
      return answer(() -> {
        Security found = security(path);
        return found.owner().equals(owner()) && found.allowsOnly(List.of(owner()));
      }, false);
    }

    /** The SID text of one member of this process's token (TOKEN_OWNER, TOKEN_USER: each starts with a pointer to the SID). */
    private static String tokenSid(int member) throws Throwable {
      try (Arena arena = Arena.ofConfined()) {
        MemorySegment token = arena.allocate(POINTER);
        MemorySegment process = (MemorySegment) kernel32("GetCurrentProcess", FunctionDescriptor.of(POINTER)).invokeExact();
        if ((int) advapi32("OpenProcessToken", FunctionDescriptor.of(INT, POINTER, INT, POINTER)).invokeExact(process, TOKEN_QUERY, token) == 0) {
          return "";
        }
        try {
          MemorySegment information = arena.allocate(TOKEN_INFORMATION_BYTES, POINTER.byteAlignment());
          int read = (int) advapi32("GetTokenInformation", FunctionDescriptor.of(INT, POINTER, INT, POINTER, INT, POINTER))
              .invokeExact(token.get(POINTER, 0), member, information, (int) TOKEN_INFORMATION_BYTES, arena.allocate(INT));
          return read == 0 ? "" : sidText(information.get(POINTER, 0));
        } finally {
          int closed = (int) kernel32("CloseHandle", FunctionDescriptor.of(INT, POINTER)).invokeExact(token.get(POINTER, 0));
        }
      }
    }

    /** The text of a SID (S-1-...), "" when it has none. */
    private static String sidText(MemorySegment sid) throws Throwable {
      try (Arena arena = Arena.ofConfined()) {
        MemorySegment text = arena.allocate(POINTER);
        if ((int) advapi32("ConvertSidToStringSidW", FunctionDescriptor.of(INT, POINTER, POINTER)).invokeExact(sid, text) == 0) {
          return "";
        }
        try {
          return text.get(POINTER, 0).reinterpret(SID_TEXT_BYTES).getString(0, StandardCharsets.UTF_16LE);
        } finally {
          free(text.get(POINTER, 0));
        }
      }
    }

    private static void free(MemorySegment allocated) throws Throwable {
      MemorySegment freed = (MemorySegment) kernel32("LocalFree", FunctionDescriptor.of(POINTER, POINTER)).invokeExact(allocated);
    }

    /** The owner and access list of the path; one that cannot be read has no owner (""). GetNamedSecurityInfoW and SetNamedSecurityInfoW
     * open the path by name and would follow a junction to what it points to, so a path that is a reparse point (a junction, a symbolic
     * link, any other: GetFileAttributesW reads the path itself and follows nothing) is not read: it has no owner either, and is refused
     * by every check before anything behind it is read or written. */
    private static Security security(Path path) throws Throwable {
      try (Arena arena = Arena.ofConfined()) {
        MemorySegment name = arena.allocateFrom(path.toString(), StandardCharsets.UTF_16LE);
        MemorySegment owner = arena.allocate(POINTER);
        MemorySegment acl = arena.allocate(POINTER);
        MemorySegment descriptor = arena.allocate(POINTER);
        int attributes = (int) kernel32("GetFileAttributesW", FunctionDescriptor.of(INT, POINTER)).invokeExact(name);
        if ((attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0) {
          return new Security("", List.of(), false);
        }
        int status = (int) advapi32("GetNamedSecurityInfoW", FunctionDescriptor.of(INT, POINTER, INT, INT, POINTER, POINTER, POINTER, POINTER, POINTER))
            .invokeExact(name, SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION, owner, MemorySegment.NULL, acl, MemorySegment.NULL, descriptor);
        if (status != 0) {
          return new Security("", List.of(), false);
        }
        try {
          boolean listed = !acl.get(POINTER, 0).equals(MemorySegment.NULL);
          return new Security(sidText(owner.get(POINTER, 0)), listed ? allowedBy(acl.get(POINTER, 0)) : List.of(), listed);
        } finally {
          free(descriptor.get(POINTER, 0));
        }
      }
    }

    /** Who the access list allows: the SID of every entry that is not a deny entry (ACL header: revision, size at 2, entry count at 4,
     * entries from 8; each entry: type at 0, size at 2, mask at 4, then the SID). An entry that is neither a deny nor a plain allow entry
     * is "", which is no account's SID, so a list that holds one never passes. */
    private static List<String> allowedBy(MemorySegment acl) throws Throwable {
      MemorySegment list = acl.reinterpret(Short.toUnsignedLong(acl.reinterpret(8).get(SHORT, 2)));
      List<String> allowed = new ArrayList<>();
      long entry = 8;
      for (int index = 0; index < Short.toUnsignedInt(list.get(SHORT, 4)); index++) {
        byte kind = list.get(ValueLayout.JAVA_BYTE, entry);
        if (kind != ACCESS_DENIED_ACE_TYPE) {
          allowed.add(kind == ACCESS_ALLOWED_ACE_TYPE ? sidText(list.asSlice(entry + 8)) : "");
        }
        entry += Short.toUnsignedInt(list.get(SHORT, entry + 2));
      }
      return allowed;
    }

    /** Replaces the access list of a path the owner has with one entry, full access for the owner, inherited by files and folders inside
     * and protected from the parent's entries; answers whether the path now allows the owner alone. */
    private static boolean locked(Path path, String owner) throws Throwable {
      try (Arena arena = Arena.ofConfined()) {
        MemorySegment sid = arena.allocate(POINTER);
        if ((int) advapi32("ConvertStringSidToSidW", FunctionDescriptor.of(INT, POINTER, POINTER)).invokeExact(arena.allocateFrom(owner, StandardCharsets.UTF_16LE), sid) == 0) {
          return false;
        }
        try {
          MemorySegment acl = arena.allocate(OWNER_ONLY_ACL_BYTES, POINTER.byteAlignment());
          int initialized = (int) advapi32("InitializeAcl", FunctionDescriptor.of(INT, POINTER, INT, INT)).invokeExact(acl, OWNER_ONLY_ACL_BYTES, ACL_REVISION);
          int added = (int) advapi32("AddAccessAllowedAceEx", FunctionDescriptor.of(INT, POINTER, INT, INT, INT, POINTER))
              .invokeExact(acl, ACL_REVISION, INHERIT_TO_FILES_AND_FOLDERS, FILE_ALL_ACCESS, sid.get(POINTER, 0));
          int set = (int) advapi32("SetNamedSecurityInfoW", FunctionDescriptor.of(INT, POINTER, INT, INT, POINTER, POINTER, POINTER, POINTER))
              .invokeExact(arena.allocateFrom(path.toString(), StandardCharsets.UTF_16LE), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                  MemorySegment.NULL, MemorySegment.NULL, acl, MemorySegment.NULL);
        } finally {
          free(sid.get(POINTER, 0));
        }
        return ownerOnly(path);
      }
    }
  }
}
