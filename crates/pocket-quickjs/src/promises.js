import { promises } from "fs";

export const {
  readFile,
  writeFile,
  appendFile,
  control,
  stat,
  lstat,
  readdir,
  mkdir,
  mkdtemp,
  rm,
  rmdir,
  unlink,
  rename,
  copyFile,
  cp,
  symlink,
  readlink,
  link,
  realpath,
  chmod,
  utimes,
  truncate,
  access,
  constants,
} = promises;

export default promises;
