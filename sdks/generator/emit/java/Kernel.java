package io.github.ishharness.internal;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.errors.IshError;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.nio.charset.StandardCharsets;
import java.nio.file.FileSystems;
import java.nio.file.Files;
import java.nio.file.LinkOption;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.nio.file.attribute.AclEntry;
import java.nio.file.attribute.AclEntryFlag;
import java.nio.file.attribute.AclEntryPermission;
import java.nio.file.attribute.AclEntryType;
import java.nio.file.attribute.AclFileAttributeView;
import java.nio.file.attribute.FileAttribute;
import java.nio.file.attribute.PosixFilePermission;
import java.nio.file.attribute.PosixFilePermissions;
import java.nio.file.attribute.UserPrincipal;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.Collections;
import java.util.EnumSet;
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

  /** The library bytes extracted under the user's own cache folder ({@link #cacheBase}); answers the path of the file to load. A cache
   * folder that cannot be used (a read-only home) falls back to the user's own folder in the temporary directory ({@link #temporaryBase}). */
  public static String extractBytes(String name, byte[] bytes) throws IOException {
    String temporary = System.getProperty("java.io.tmpdir");
    String user = userTag();
    try {
      return extractBytesIn(cacheBase(System.getenv(), system(), temporary, user), name, bytes);
    } catch (IOException | RuntimeException error) {
      try {
        return extractBytesIn(temporaryBase(temporary, user), name, bytes);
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

  /** The user's name for the temporary folder: the user id on Unix; on Windows the first 16 hex digits of the sha256 of the account that
   * owns this JVM's new files. */
  public static String userTag() throws IOException {
    return posix() ? Long.toString(uid()) : digest(owner().getName().getBytes(StandardCharsets.UTF_8)).substring(0, 16);
  }

  /** The path when it is absolute; a relative location in the environment is ignored, as the XDG rules say. */
  private static Optional<Path> absolute(String value) {
    return Optional.ofNullable(value).filter(text -> !text.isEmpty()).map(Path::of).filter(Path::isAbsolute);
  }

  /** The library bytes at {@code <base>/native/<abi>-<sha256>/<name>}: the path depends only on the content, so every JVM and every call gets
   * the same file and nothing is created per process. The base, native and {@code <abi>-<sha256>} folders are created owner-only (0700); each,
   * and the file, must be a real folder or file (not a link) owned by the current user that no one else can write, or the extraction is
   * refused (library_load_failed), because another local user who controls a folder on the path could swap the file before it is loaded. A
   * file whose sha256 is the bundled copy's is reused as it is (a loaded Windows DLL can be neither replaced nor deleted); a missing, damaged
   * or foreign one is written to a temporary file (0600) and renamed into place (concurrent JVMs are safe: a lost race finds the same bytes
   * already there). The answer is the file whose sha256 was checked last, in a folder only this user can change. */
  public static String extractBytesIn(Path base, String name, byte[] bytes) throws IOException {
    String sum = digest(bytes);
    Path nativeFolder = Path.of(base.toString(), "native");
    Path directory = Path.of(nativeFolder.toString(), Native.ABI_MAJOR + "." + Native.ABI_MINOR + "-" + sum);
    for (Path folder : List.of(base, nativeFolder, directory)) {
      privateFolder(folder);
    }
    Path library = Path.of(directory.toString(), name);
    if (!verified(library, sum)) {
      publish(directory, library, bytes);
      if (!verified(library, sum)) {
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
  private static UserPrincipal ownerPrincipal;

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

  /** The account that owns this JVM's new files and folders (Windows; asked once): what every extraction folder must belong to. */
  private static synchronized UserPrincipal owner() throws IOException {
    if (ownerPrincipal == null) {
      ownerPrincipal = (UserPrincipal) probe(Path.of(System.getProperty("java.io.tmpdir")), "owner:owner");
    }
    return ownerPrincipal;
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

  /** Whether a file or folder belongs to the current user and no one else can change it: on Unix by owner and mode; on Windows by owner and
   * access list ({@link #ownedAndLocked}). */
  private static boolean isPrivate(Path path) throws IOException {
    return posix() ? ownedAndClosed(path) : ownedAndLocked(path);
  }

  private static boolean ownedAndClosed(Path path) throws IOException {
    Object owner = Files.getAttribute(path, "unix:uid", LinkOption.NOFOLLOW_LINKS);
    Set<PosixFilePermission> permissions = Files.getPosixFilePermissions(path, LinkOption.NOFOLLOW_LINKS);
    return Long.valueOf(uid()).equals(owner instanceof Integer id ? Integer.toUnsignedLong(id) : null)
        && Collections.disjoint(permissions, Set.of(PosixFilePermission.GROUP_WRITE, PosixFilePermission.OTHERS_WRITE));
  }

  /** Windows: the path belongs to the account that owns this JVM's files, and its access list allows that account alone. Windows folders
   * carry access lists, not modes: one created in a shared temporary directory inherits entries that let any user add files, so a path the
   * account owns is first locked to it (one entry, full access, inherited by what is created inside); one another account owns is refused
   * and left alone. */
  private static boolean ownedAndLocked(Path path) throws IOException {
    AclFileAttributeView view = Files.getFileAttributeView(path, AclFileAttributeView.class, LinkOption.NOFOLLOW_LINKS);
    UserPrincipal owner = owner();
    return view != null && owner.equals(view.getOwner()) && onlyOwner(locked(view, owner), owner);
  }

  /** The access list after replacing one that allows anyone but the owner with the owner-only list. */
  private static List<AclEntry> locked(AclFileAttributeView view, UserPrincipal owner) throws IOException {
    if (!onlyOwner(view.getAcl(), owner)) {
      view.setAcl(List.of(AclEntry.newBuilder().setType(AclEntryType.ALLOW).setPrincipal(owner).setPermissions(EnumSet.allOf(AclEntryPermission.class))
          .setFlags(AclEntryFlag.FILE_INHERIT, AclEntryFlag.DIRECTORY_INHERIT).build()));
    }
    return view.getAcl();
  }

  /** Whether every entry of the access list is a deny entry or allows the owner (no one else is allowed anything). */
  public static boolean onlyOwner(List<AclEntry> acl, UserPrincipal owner) {
    return acl.stream().allMatch(entry -> entry.type() != AclEntryType.ALLOW || entry.principal().equals(owner));
  }

  /** Creates the folder (and any missing parent) owner-only and checks it is a real folder of the current user that no one else can write. */
  private static void privateFolder(Path folder) throws IOException {
    try {
      Files.createDirectories(folder, ownerOnly("rwx------"));
    } catch (IOException error) {
      throw HostErrors.raise("library_load_failed", Map.of("path", Wire.str(folder.toString())), error);
    }
    if (!Files.isDirectory(folder, LinkOption.NOFOLLOW_LINKS) || !isPrivate(folder)) {
      throw HostErrors.raise("library_load_failed", Map.of("path", Wire.str(folder.toString())), null);
    }
  }

  private static String digest(byte[] bytes) {
    try {
      return HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(bytes));
    } catch (NoSuchAlgorithmException error) {
      throw HostErrors.raise("library_load_failed", Map.of("path", Wire.str("SHA-256")), error);
    }
  }

  /** Whether the library is a regular file of the current user that no one else can write and whose sha256 is {@code sum}. */
  private static boolean verified(Path library, String sum) {
    try {
      return Files.isRegularFile(library, LinkOption.NOFOLLOW_LINKS) && isPrivate(library) && digest(Files.readAllBytes(library)).equals(sum);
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
      loaded = ready(Native.open(found));
    } catch (LinkageError | IllegalArgumentException error) {
      throw HostErrors.raise("library_load_failed", Map.of("path", Wire.str(found)), error);
    }
    return loaded;
  }
}
