/**
 * The fixed wording of a reply's file cards. Which files a reply has,
 * what kind each is, and whether it opens are the engine's and the
 * host's (the transcript's `files`); nothing here works those out.
 */

/** At most this many cards under one reply; the rest are counted. */
export const CARD_LIMIT = 8;

/** Said over a workbook's picture when the host reports formula results
    that are missing or out of date: the picture shows those cells empty,
    or as they were before a cell was changed. */
export const AWAITS_RESULTS =
  "Formula results update once the file has been opened in a spreadsheet program.";

/** Said above cards for files the engine marks as an earlier turn's. */
export const EARLIER_TURN = "Changed in an earlier turn that did not finish:";

/** Said in the page's box when the system drew nothing for the file. */
export const NO_PREVIEW = "No preview for this file.";
